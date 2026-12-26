//! Lowers an imported ONNX model to an hcode program plus a safetensors bundle.
//!
//! The hcode tensor kernels are narrower than ONNX, so lowering refuses whatever
//! has no kernel instead of approximating it: tensor `+` and `*` need equal
//! shapes, `softmax` runs over the last axis, `concat` over the first, `transpose`
//! swaps a rank-2 tensor, and there is no tensor `exp`, `ln` or `tanh`. A bias
//! row that ONNX broadcasts is expanded explicitly, up to `MAX_EXPANDED_ROWS`.
//!
//! The program computes in hcode's deterministic `f64`, so its results are the
//! hcode semantics of the model and need not match another runtime bit for bit.
//! Every replica of one program and bundle produces the same canonical output.

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::onnx_import::{Attr, DType, ImportedModel, ImportedNode};

/// Name of the artifact that holds the weights.
pub const WEIGHTS_ARTIFACT_ID: &str = "model";
/// The task source limit of the platform.
pub const MAX_SOURCE_BYTES: usize = 64 * 1024;
/// Most rows a bias may be repeated to, since each copy is spelled out in the source.
pub const MAX_EXPANDED_ROWS: u64 = 256;
const MAX_WEIGHT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LowerError {
    /// Only one model input and one model output can be lowered.
    UnsupportedSignature(&'static str),
    /// The operator, or this use of it, has no hcode kernel.
    NoKernel {
        op: String,
        reason: &'static str,
    },
    SourceTooLarge,
    WeightsTooLarge,
}

impl std::fmt::Display for LowerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSignature(why) => write!(f, "cannot lower this model: {why}"),
            Self::NoKernel { op, reason } => write!(f, "{op} has no hcode kernel here: {reason}"),
            Self::SourceTooLarge => write!(f, "the program exceeds {MAX_SOURCE_BYTES} bytes"),
            Self::WeightsTooLarge => write!(f, "the weights exceed {MAX_WEIGHT_BYTES} bytes"),
        }
    }
}

impl std::error::Error for LowerError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HcodeProgram {
    /// hcode source. The task input is the model input as nested lists.
    pub source: String,
    /// A safetensors bundle for the artifact `WEIGHTS_ARTIFACT_ID`. Empty tensors list means no weights.
    pub weights: Vec<u8>,
    pub input_shape: Vec<u64>,
    pub output_shape: Vec<u64>,
}

fn no_kernel(node: &ImportedNode, reason: &'static str) -> LowerError {
    LowerError::NoKernel {
        op: node.op.clone(),
        reason,
    }
}

struct Emitter<'a> {
    model: &'a ImportedModel,
    source: String,
    next: usize,
    /// ONNX value name to (hcode variable, shape).
    vars: HashMap<String, (String, Vec<u64>)>,
    /// Weights in first-use order.
    used_weights: Vec<usize>,
}

impl Emitter<'_> {
    fn fresh(&mut self) -> String {
        self.next += 1;
        format!("v{}", self.next)
    }

    fn line(&mut self, text: &str) {
        self.source.push_str(text);
        self.source.push('\n');
    }

    fn value(&mut self, name: &str) -> (String, Vec<u64>) {
        if let Some(found) = self.vars.get(name) {
            return found.clone();
        }
        // Not yet seen, so it is a weight; the importer guarantees every operand is defined.
        let (index, init) = self
            .model
            .initializers
            .iter()
            .enumerate()
            .find(|(_, init)| init.name == name)
            .expect("the importer defines every operand");
        let var = self.fresh();
        self.used_weights.push(index);
        let line = format!("let {var} = load_tensor(\"{WEIGHTS_ARTIFACT_ID}\", \"w{index}\");");
        self.line(&line);
        let shape = init.shape.clone();
        self.vars
            .insert(name.to_owned(), (var.clone(), shape.clone()));
        (var, shape)
    }

    /// Makes `var` of shape `from` usable where shape `to` is expected, or refuses.
    fn expand(
        &mut self,
        node: &ImportedNode,
        var: &str,
        from: &[u64],
        to: &[u64],
    ) -> Result<String, LowerError> {
        if from == to {
            return Ok(var.to_owned());
        }
        let row_like =
            to.len() == 2 && (from == [to[1]] || from == [1, to[1]]) && to[0] <= MAX_EXPANDED_ROWS;
        if !row_like {
            return Err(no_kernel(
                node,
                "broadcasting is only supported for a bias row",
            ));
        }
        let row = self.fresh();
        let line = format!("let {row} = reshape({var}, [1, {}]);", to[1]);
        self.line(&line);
        if to[0] == 1 {
            return Ok(row);
        }
        let copies = vec![row.as_str(); usize::try_from(to[0]).unwrap_or(0)].join(", ");
        let out = self.fresh();
        let line = format!("let {out} = concat([{copies}]);");
        self.line(&line);
        Ok(out)
    }
}

fn last_axis(node: &ImportedNode, rank: usize, default: i64) -> Option<usize> {
    let raw = match node.attributes.get("axis") {
        Some(Attr::Int(value)) => *value,
        _ => default,
    };
    let rank = i64::try_from(rank).ok()?;
    usize::try_from(if raw < 0 { raw + rank } else { raw }).ok()
}

/// Lowers the model. See the module documentation for what has a kernel.
pub fn lower_to_hcode(model: &ImportedModel) -> Result<HcodeProgram, LowerError> {
    let [input] = model.inputs.as_slice() else {
        return Err(LowerError::UnsupportedSignature(
            "exactly one input is supported",
        ));
    };
    let [output] = model.outputs.as_slice() else {
        return Err(LowerError::UnsupportedSignature(
            "exactly one output is supported",
        ));
    };
    let mut emitter = Emitter {
        model,
        source: String::new(),
        next: 0,
        vars: HashMap::new(),
        used_weights: Vec::new(),
    };
    let input_var = emitter.fresh();
    let dims = |shape: &[u64]| {
        shape
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    emitter.line(&format!("let {input_var} = cast(tensor(input), \"f64\");"));
    emitter
        .vars
        .insert(input.name.clone(), (input_var, input.shape.clone()));

    for node in &model.nodes {
        let result = match node.op.as_str() {
            "Identity" => emitter.value(&node.inputs[0]).0,
            "Relu" | "Gelu" | "Softmax" => {
                let (operand, shape) = emitter.value(&node.inputs[0]);
                let function = match node.op.as_str() {
                    "Relu" => "relu",
                    "Gelu" => {
                        // hcode implements the tanh form. The default ONNX form uses erf.
                        if node.attributes.get("approximate") != Some(&Attr::Str("tanh".into())) {
                            return Err(no_kernel(node, "only approximate=\"tanh\" has a kernel"));
                        }
                        "gelu"
                    }
                    _ => {
                        if last_axis(node, shape.len(), -1) != shape.len().checked_sub(1) {
                            return Err(no_kernel(node, "softmax runs over the last axis only"));
                        }
                        "softmax"
                    }
                };
                let var = emitter.fresh();
                emitter.line(&format!("let {var} = {function}({operand});"));
                var
            }
            "Exp" | "Log" | "Tanh" => {
                return Err(no_kernel(node, "hcode has no tensor kernel for it"));
            }
            "MatMul" => {
                let (left, _) = emitter.value(&node.inputs[0]);
                let (right, _) = emitter.value(&node.inputs[1]);
                let var = emitter.fresh();
                emitter.line(&format!("let {var} = matmul({left}, {right});"));
                var
            }
            "Add" | "Mul" => {
                let (left, left_shape) = emitter.value(&node.inputs[0]);
                let (right, right_shape) = emitter.value(&node.inputs[1]);
                let target = &node.output_shape;
                let left = emitter.expand(node, &left, &left_shape, target)?;
                let right = emitter.expand(node, &right, &right_shape, target)?;
                let operator = if node.op == "Add" { '+' } else { '*' };
                let var = emitter.fresh();
                emitter.line(&format!("let {var} = {left} {operator} {right};"));
                var
            }
            "Gemm" => {
                let flag = |name: &str| matches!(node.attributes.get(name), Some(Attr::Int(1)));
                let (mut left, _) = emitter.value(&node.inputs[0]);
                let (mut right, _) = emitter.value(&node.inputs[1]);
                if flag("transA") {
                    let var = emitter.fresh();
                    emitter.line(&format!("let {var} = transpose({left});"));
                    left = var;
                }
                if flag("transB") {
                    let var = emitter.fresh();
                    emitter.line(&format!("let {var} = transpose({right});"));
                    right = var;
                }
                let mut var = emitter.fresh();
                emitter.line(&format!("let {var} = matmul({left}, {right});"));
                if let Some(bias) = node.inputs.get(2) {
                    let (bias_var, bias_shape) = emitter.value(bias);
                    let bias_var =
                        emitter.expand(node, &bias_var, &bias_shape, &node.output_shape)?;
                    let sum = emitter.fresh();
                    emitter.line(&format!("let {sum} = {var} + {bias_var};"));
                    var = sum;
                }
                var
            }
            "Transpose" => {
                let (operand, shape) = emitter.value(&node.inputs[0]);
                let swaps = matches!(node.attributes.get("perm"), None | Some(Attr::Ints(_)))
                    && shape.len() == 2
                    && match node.attributes.get("perm") {
                        Some(Attr::Ints(perm)) => perm.as_slice() == [1, 0],
                        _ => true,
                    };
                if !swaps {
                    return Err(no_kernel(node, "transpose swaps a rank-2 tensor only"));
                }
                let var = emitter.fresh();
                emitter.line(&format!("let {var} = transpose({operand});"));
                var
            }
            "Reshape" => {
                let (operand, _) = emitter.value(&node.inputs[0]);
                let var = emitter.fresh();
                let target = dims(&node.output_shape);
                emitter.line(&format!("let {var} = reshape({operand}, [{target}]);"));
                var
            }
            "Concat" => {
                let first_rank = emitter.value(&node.inputs[0]).1.len();
                if last_axis(node, first_rank, 0) != Some(0) {
                    return Err(no_kernel(node, "concat joins along the first axis only"));
                }
                let mut operands = Vec::new();
                for input in &node.inputs {
                    operands.push(emitter.value(input).0);
                }
                let var = emitter.fresh();
                emitter.line(&format!("let {var} = concat([{}]);", operands.join(", ")));
                var
            }
            _ => return Err(no_kernel(node, "no lowering exists")),
        };
        emitter
            .vars
            .insert(node.output.clone(), (result, node.output_shape.clone()));
    }

    let (result, _) = emitter.value(&output.name);
    emitter.line(&format!("return tolist({result});"));
    if emitter.source.len() > MAX_SOURCE_BYTES {
        return Err(LowerError::SourceTooLarge);
    }
    let weights = safetensors(model, &emitter.used_weights)?;
    Ok(HcodeProgram {
        source: emitter.source,
        weights,
        input_shape: input.shape.clone(),
        output_shape: output.shape.clone(),
    })
}

/// The used float weights as a safetensors bundle, named `w<index>` by initializer position.
fn safetensors(model: &ImportedModel, used: &[usize]) -> Result<Vec<u8>, LowerError> {
    let mut header = String::from("{");
    let mut data: Vec<u8> = Vec::new();
    for (position, index) in used.iter().enumerate() {
        let init = &model.initializers[*index];
        if init.dtype != DType::Float32 {
            return Err(LowerError::UnsupportedSignature(
                "an integer tensor is used as data",
            ));
        }
        let start = data.len();
        data.extend_from_slice(&init.data);
        if data.len() > MAX_WEIGHT_BYTES {
            return Err(LowerError::WeightsTooLarge);
        }
        if position > 0 {
            header.push(',');
        }
        let shape = init
            .shape
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let _ = write!(
            header,
            "\"w{index}\":{{\"dtype\":\"F32\",\"shape\":[{shape}],\"data_offsets\":[{start},{}]}}",
            data.len()
        );
    }
    header.push('}');
    let mut bundle = u64::try_from(header.len())
        .unwrap_or(0)
        .to_le_bytes()
        .to_vec();
    bundle.extend_from_slice(header.as_bytes());
    bundle.extend_from_slice(&data);
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onnx_import::fixtures::*;
    use crate::onnx_import::import_onnx;
    use managed_function_runtime::{
        ExecutionLimits, ManagedExecutor, TensorArtifacts, render_output,
    };
    use sha2::{Digest, Sha256};

    /// Runs the program in the real hcode runtime and returns its output as nested JSON.
    fn execute(
        program: &HcodeProgram,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let mut artifacts = TensorArtifacts::default();
        if program.weights.len() > 8 + 2 {
            let digest = format!("sha256:{:x}", Sha256::digest(&program.weights));
            artifacts
                .insert(
                    WEIGHTS_ARTIFACT_ID.to_owned(),
                    program.weights.clone(),
                    &digest,
                )
                .map_err(|error| error.to_string())?;
        }
        let mut limits = ExecutionLimits::for_managed_function_budget(5_000_000);
        limits.max_collection_items = 1_000_000;
        let result = ManagedExecutor
            .execute_json_input_with_artifacts(
                &program.source,
                limits,
                &input.to_string(),
                &artifacts,
                None,
            )
            .map_err(|error| error.to_string())?;
        serde_json::from_str(&render_output(&result.value)).map_err(|error| error.to_string())
    }

    fn lowered(bytes: &[u8]) -> Result<HcodeProgram, LowerError> {
        lower_to_hcode(&import_onnx(bytes).expect("the fixture imports"))
    }

    // --- Independent reference, plain f64 loops. ---------------------------------

    type Mat = Vec<Vec<f64>>;

    #[expect(clippy::cast_possible_truncation, reason = "the weights are F32")]
    fn weights(count: usize, seed: f64) -> Vec<f32> {
        (0..count)
            .map(|i| (((i as f64 + 1.0) * seed).sin() * 0.7) as f32)
            .collect()
    }
    fn as_mat(values: &[f32], rows: usize, cols: usize) -> Mat {
        (0..rows)
            .map(|r| (0..cols).map(|c| f64::from(values[r * cols + c])).collect())
            .collect()
    }
    fn matmul(a: &Mat, b: &Mat) -> Mat {
        (0..a.len())
            .map(|i| {
                (0..b[0].len())
                    .map(|j| (0..b.len()).map(|k| a[i][k] * b[k][j]).sum())
                    .collect()
            })
            .collect()
    }
    fn transpose(a: &Mat) -> Mat {
        (0..a[0].len())
            .map(|j| (0..a.len()).map(|i| a[i][j]).collect())
            .collect()
    }
    fn add_row(a: &Mat, row: &[f64]) -> Mat {
        a.iter()
            .map(|r| r.iter().zip(row).map(|(x, y)| x + y).collect())
            .collect()
    }
    fn relu(a: &Mat) -> Mat {
        a.iter()
            .map(|r| r.iter().map(|x| x.max(0.0)).collect())
            .collect()
    }
    fn gelu_tanh(a: &Mat) -> Mat {
        a.iter()
            .map(|r| {
                r.iter()
                    .map(|x| {
                        0.5 * x
                            * (1.0
                                + ((2.0 / std::f64::consts::PI).sqrt()
                                    * (x + 0.044_715 * x * x * x))
                                    .tanh())
                    })
                    .collect()
            })
            .collect()
    }
    fn softmax(a: &Mat) -> Mat {
        a.iter()
            .map(|r| {
                let max = r.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                let exps: Vec<f64> = r.iter().map(|x| (x - max).exp()).collect();
                let total: f64 = exps.iter().sum();
                exps.iter().map(|e| e / total).collect()
            })
            .collect()
    }
    fn to_json(a: &Mat) -> serde_json::Value {
        serde_json::json!(a)
    }
    fn assert_close(actual: &serde_json::Value, expected: &Mat) {
        let rows = actual.as_array().expect("output is a list of rows");
        assert_eq!(rows.len(), expected.len(), "row count");
        for (row, want) in rows.iter().zip(expected) {
            let row = row.as_array().expect("row");
            assert_eq!(row.len(), want.len(), "column count");
            for (got, want) in row.iter().zip(want) {
                let got = got.as_f64().expect("number");
                assert!(
                    (got - want).abs() <= 1e-9 * (1.0 + want.abs()),
                    "{got} vs {want}"
                );
            }
        }
    }

    #[test]
    fn a_dense_network_matches_the_reference_computation() {
        // y = softmax(relu(x @ w^T + b)), with x[3,4], w[5,4] used transposed, b[5] broadcast over 3 rows.
        let (w, b) = (weights(20, 0.37), weights(5, 1.1));
        let bytes = model(
            &[("", 17)],
            vec![
                node("Gemm", &["x", "w", "b"], "h", &[attr_int("transB", 1)]),
                node("Relu", &["h"], "r", &[]),
                node("Softmax", &["r"], "y", &[attr_int("axis", -1)]),
            ],
            vec![float_init("w", &[5, 4], &w), float_init("b", &[5], &b)],
            vec![fixed("x", &[3, 4])],
            vec![fixed("y", &[3, 5])],
        );
        let program = lowered(&bytes).unwrap();
        assert_eq!(program.input_shape, vec![3, 4]);
        let x: Mat = vec![
            vec![0.5, -1.0, 2.0, 0.25],
            vec![1.5, 0.0, -0.5, 1.0],
            vec![-2.0, 1.0, 0.75, -0.125],
        ];
        let hidden = add_row(
            &matmul(&x, &transpose(&as_mat(&w, 5, 4))),
            &b.iter().map(|v| f64::from(*v)).collect::<Vec<_>>(),
        );
        let expected = softmax(&relu(&hidden));
        assert_close(&execute(&program, &to_json(&x)).unwrap(), &expected);
    }

    #[test]
    fn matmul_add_gelu_transpose_reshape_and_concat_match_the_reference() {
        // m = x[2,3] @ w[3,2]; a = m + c[2,2]; g = gelu(a); t = transpose(g)[2,2];
        // r = reshape(t, [4,1]) ; k = concat(r, r) along axis 0 -> [8,1]
        let (w, bias) = (weights(6, 0.9), weights(4, 0.21));
        let gelu_tanh_attr = cat(&[
            field_bytes(1, b"approximate"),
            field_bytes(4, b"tanh"),
            field_varint(20, 3),
        ]);
        let bytes = model(
            &[("", 20)],
            vec![
                node("MatMul", &["x", "w"], "m", &[]),
                node("Add", &["m", "c"], "a", &[]),
                node("Gelu", &["a"], "g", &[gelu_tanh_attr]),
                node("Transpose", &["g"], "t", &[]),
                node("Reshape", &["t", "shape"], "r", &[]),
                node("Concat", &["r", "r"], "k", &[attr_int("axis", 0)]),
            ],
            vec![
                float_init("w", &[3, 2], &w),
                float_init("c", &[2, 2], &bias),
                int_init("shape", &[4, 1]),
            ],
            vec![fixed("x", &[2, 3])],
            vec![fixed("k", &[8, 1])],
        );
        let program = lowered(&bytes).unwrap();
        let x: Mat = vec![vec![0.3, -0.8, 1.2], vec![1.1, 0.4, -0.6]];
        let a: Mat = matmul(&x, &as_mat(&w, 3, 2))
            .iter()
            .zip(as_mat(&bias, 2, 2))
            .map(|(r, cr)| r.iter().zip(cr).map(|(p, q)| p + q).collect())
            .collect();
        let t = transpose(&gelu_tanh(&a));
        let flat: Vec<f64> = t.iter().flatten().copied().collect();
        let expected: Mat = flat.iter().chain(flat.iter()).map(|v| vec![*v]).collect();
        assert_close(&execute(&program, &to_json(&x)).unwrap(), &expected);
    }

    #[test]
    fn the_same_program_and_bundle_give_the_same_output_every_time() {
        let bytes = model(
            &[("", 17)],
            vec![node("MatMul", &["x", "w"], "y", &[])],
            vec![float_init("w", &[2, 2], &weights(4, 0.5))],
            vec![fixed("x", &[1, 2])],
            vec![fixed("y", &[1, 2])],
        );
        let (first, second) = (lowered(&bytes).unwrap(), lowered(&bytes).unwrap());
        assert_eq!(first, second);
        let input = serde_json::json!([[0.25, -0.5]]);
        assert_eq!(
            execute(&first, &input).unwrap(),
            execute(&second, &input).unwrap()
        );
    }

    fn refused(bytes: &[u8]) -> LowerError {
        lowered(bytes).unwrap_err()
    }

    #[test]
    fn operators_without_a_kernel_are_refused_with_the_reason() {
        for op in ["Exp", "Log", "Tanh"] {
            let bytes = model(
                &[("", 17)],
                vec![node(op, &["x"], "y", &[])],
                vec![],
                vec![fixed("x", &[2])],
                vec![fixed("y", &[2])],
            );
            assert!(
                matches!(refused(&bytes), LowerError::NoKernel { op: ref name, .. } if name == op)
            );
        }
        let softmax_axis0 = model(
            &[("", 17)],
            vec![node("Softmax", &["x"], "y", &[attr_int("axis", 0)])],
            vec![],
            vec![fixed("x", &[2, 3])],
            vec![fixed("y", &[2, 3])],
        );
        assert!(matches!(
            refused(&softmax_axis0),
            LowerError::NoKernel { .. }
        ));
        let concat_axis1 = model(
            &[("", 17)],
            vec![node("Concat", &["x", "x"], "y", &[attr_int("axis", 1)])],
            vec![],
            vec![fixed("x", &[2, 3])],
            vec![fixed("y", &[2, 6])],
        );
        assert!(matches!(
            refused(&concat_axis1),
            LowerError::NoKernel { .. }
        ));
        let erf_gelu = model(
            &[("", 20)],
            vec![node("Gelu", &["x"], "y", &[])],
            vec![],
            vec![fixed("x", &[2])],
            vec![fixed("y", &[2])],
        );
        assert!(matches!(refused(&erf_gelu), LowerError::NoKernel { .. }));
        let perm = model(
            &[("", 17)],
            vec![node(
                "Transpose",
                &["x"],
                "y",
                &[attr_ints("perm", &[0, 2, 1])],
            )],
            vec![],
            vec![fixed("x", &[1, 2, 3])],
            vec![fixed("y", &[1, 3, 2])],
        );
        assert!(matches!(refused(&perm), LowerError::NoKernel { .. }));
    }

    #[test]
    fn broadcasts_beyond_a_bias_row_and_oversized_expansions_are_refused() {
        let column = model(
            &[("", 17)],
            vec![node("Add", &["a", "b"], "y", &[])],
            vec![float_init("b", &[2, 1], &[1.0, 2.0])],
            vec![fixed("a", &[2, 3])],
            vec![fixed("y", &[2, 3])],
        );
        assert!(matches!(refused(&column), LowerError::NoKernel { .. }));
        let tall = model(
            &[("", 17)],
            vec![node("Add", &["a", "b"], "y", &[])],
            vec![float_init("b", &[3], &[1.0, 2.0, 3.0])],
            vec![fixed("a", &[MAX_EXPANDED_ROWS + 1, 3])],
            vec![fixed("y", &[MAX_EXPANDED_ROWS + 1, 3])],
        );
        assert!(matches!(refused(&tall), LowerError::NoKernel { .. }));
    }

    #[test]
    fn only_single_input_single_output_models_are_lowered() {
        let two_inputs = model(
            &[("", 17)],
            vec![node("Add", &["a", "b"], "y", &[])],
            vec![],
            vec![fixed("a", &[2]), fixed("b", &[2])],
            vec![fixed("y", &[2])],
        );
        assert!(matches!(
            refused(&two_inputs),
            LowerError::UnsupportedSignature(_)
        ));
    }

    #[test]
    fn a_wrong_shaped_input_fails_inside_the_runtime_instead_of_producing_output() {
        let bytes = model(
            &[("", 17)],
            vec![node("MatMul", &["x", "w"], "y", &[])],
            vec![float_init("w", &[2, 2], &weights(4, 0.5))],
            vec![fixed("x", &[1, 2])],
            vec![fixed("y", &[1, 2])],
        );
        let program = lowered(&bytes).unwrap();
        assert!(execute(&program, &serde_json::json!([[1.0, 2.0, 3.0]])).is_err());
    }
}

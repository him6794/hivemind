# S1 teacher-forcing measurement (docs/LLM_INFERENCE_PLAN_2026-11-13.md section 9).
# Requires two llama-server processes already running, both serving the same GGUF:
#   CPU reference on 127.0.0.1:18301 (-ngl 0) and candidate on 127.0.0.1:18302 (-ngl 99, Vulkan build).
# Thresholds mirror hivemind_llm_verifier::VerificationPolicy presets; verdicts are recomputed here.
import json, urllib.request, statistics
CPU = "http://127.0.0.1:18301"; VK = "http://127.0.0.1:18302"
PROMPTS = [
  "The capital of France is",
  "Explain in two sentences why the sky is blue.",
  "Write a Python function that returns the sum of a list.",
  "List three primary colors.",
  "Translate 'good morning' into Spanish.",
  "Name the largest planet in the solar system and one reason it is large.",
]
N = 16
def post(base, path, body):
    req = urllib.request.Request(base + path, data=json.dumps(body).encode(), headers={"Content-Type": "application/json"})
    return json.load(urllib.request.urlopen(req, timeout=300))
def generate(base, prompt):
    d = post(base, "/completion", {"prompt": prompt, "n_predict": N, "temperature": 0, "n_probs": 10, "cache_prompt": False})
    probs = d["completion_probabilities"]
    return [p["id"] for p in probs], probs
def tokenize(prompt):
    return post(CPU, "/tokenize", {"content": prompt})["tokens"]
def reference_at(prompt_ids, prefix):
    d = post(CPU, "/completion", {"prompt": prompt_ids + prefix, "n_predict": 1, "temperature": 0, "n_probs": 10, "cache_prompt": False})
    return d["completion_probabilities"][0]["top_logprobs"]
def evaluate(candidate_base, label):
    samples = []; text_match = 0; total = 0
    for prompt in PROMPTS:
        ids, probs = generate(candidate_base, prompt)
        pids = tokenize(prompt)
        for i, tok in enumerate(ids):
            top = reference_at(pids, ids[:i])
            ref = {t["id"]: t["logprob"] for t in top}
            cand_lp = probs[i]["logprob"]
            samples.append({"prompt": prompt[:20], "pos": i, "cand_lp": cand_lp,
                            "ref_lp": ref.get(tok), "in_topk": tok in ref,
                            "argmax_agree": top[0]["id"] == tok})
            total += 1; text_match += top[0]["id"] == tok
    return samples, text_match, total
def stats(samples, policy):
    n = len(samples)
    with_ref = [s for s in samples if s["ref_lp"] is not None]
    diffs = [abs(s["cand_lp"] - s["ref_lp"]) for s in with_ref]
    mean = statistics.fmean(diffs) if diffs else float("inf")
    topk = sum(s["in_topk"] for s in samples) / n
    outliers = sum((s["ref_lp"] is None) or (abs(s["cand_lp"] - s["ref_lp"]) > policy["single"]) for s in samples) / n
    passed = mean <= policy["mean"] and topk >= policy["topk"] and outliers <= policy["outlier"]
    return {"samples": n, "mean_abs_logprob_diff": round(mean, 4), "max_abs_logprob_diff": round(max(diffs), 4) if diffs else None,
            "top_k_hit_rate": round(topk, 4), "outlier_rate": round(outliers, 4), "passed": passed}
STRICT = {"mean": 0.15, "single": 0.60, "topk": 0.95, "outlier": 0.05}
CROSS = {"mean": 0.45, "single": 1.50, "topk": 0.85, "outlier": 0.15}
out = {}
for label, base, pol in [("same_hardware_cpu_vs_cpu", CPU, STRICT), ("cross_hardware_vulkan_igpu_vs_cpu", VK, CROSS)]:
    samples, match, total = evaluate(base, label)
    st = stats(samples, pol)
    st["argmax_agreement"] = round(match / total, 4)
    st["policy"] = "strict" if pol is STRICT else "cross_hardware_quantized"
    out[label] = st
    print(label, json.dumps(st))
import pathlib
out_path = pathlib.Path(__file__).resolve().parents[1] / "docs/evidence/llm-s1-cpu-vs-vulkan-2026-12-12.json"
json.dump(out, open(out_path, "w"), indent=2)

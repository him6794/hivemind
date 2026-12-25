#!/usr/bin/env python3
"""Calibrates the answer check of section 9 in docs/LLM_INFERENCE_PLAN_2026-11-13.md.

A reference that runs the advertised model scores answers it did not write, from the prompt and the answer's tokens
alone: nothing the Worker says about itself is used. The answers come from the advertised model and from cheaper
builds of it, so the output shows how far the check tells them apart.

  llm_answer_check_calibration.py <llama-server> <output.json> <advertised.gguf> [cheaper.gguf ...]
"""
import atexit, json, math, os, pathlib, socket, statistics, subprocess, sys, time, urllib.request

TOKENS, TOP_K, THREADS = 64, 20, os.environ.get("THREADS", "3")
TOPICS = ["why the sky is blue", "how a bicycle stays upright", "what a hash table is", "how bread rises",
          "why the sea is salty", "how vaccines work", "what inflation means", "how a rainbow forms",
          "what photosynthesis does", "how a battery stores energy", "why leaves turn red", "what gravity is",
          "how a lock works", "what a compiler does", "why cats purr", "how tides happen",
          "what a black hole is", "how sound travels", "why ice floats", "what DNA is",
          "how a fridge cools", "what an algorithm is", "why we dream", "how planes fly"]
PROMPTS = [f"<|im_start|>user\nExplain {topic} in three sentences.<|im_end|>\n<|im_start|>assistant\n" for topic in TOPICS]
# As Workers run requests: what a request leaves open is the engine's default.
MIN_P = 0.05
SAMPLING = {"temperature_0": {"temperature": 0.0, "top_p": 0.95}, "temperature_0.7": {"temperature": 0.7, "top_p": 0.95},
            "temperature_1": {"temperature": 1.0, "top_p": 0.95}}


class Server:
    def __init__(self, binary, model, port):
        self.base = f"http://127.0.0.1:{port}"
        with socket.socket() as probe:
            if probe.connect_ex(("127.0.0.1", port)) == 0:
                raise SystemExit(f"port {port} is in use: another server would answer for {model}")
        self.process = subprocess.Popen(
            [binary, "-m", model, "--host", "127.0.0.1", "--port", str(port), "-t", THREADS, "-c", "2048", "-np", "1", "-ngl", "0"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        atexit.register(self.stop)
        for _ in range(240):
            try:
                urllib.request.urlopen(self.base + "/health", timeout=2)
                return
            except OSError:
                time.sleep(0.5)
        raise SystemExit(f"{model} did not start")

    def post(self, path, body):
        request = urllib.request.Request(self.base + path, json.dumps(body).encode(), {"Content-Type": "application/json"})
        return json.load(urllib.request.urlopen(request, timeout=300))

    def stop(self):
        self.process.terminate()
        self.process.wait()


def score(reference, prompt, answer, temperature, top_p):
    """How the reference sees each token of the answer, next to what its own sampling would give on average."""
    steps = []
    for at, token in enumerate(answer):
        reply = reference.post("/completion", {"prompt": prompt + answer[:at], "n_predict": 1, "temperature": 0,
                                               "n_probs": TOP_K, "cache_prompt": True})
        if not reply.get("completion_probabilities"):
            continue  # the reference would end the answer here, and llama-server then gives no figures
        top = [(t["id"], t["logprob"]) for t in reply["completion_probabilities"][0]["top_logprobs"]]
        best, known = top[0][1], dict(top)
        gap = best - known.get(token, top[-1][1])
        expected = variance = 0.0
        if temperature > 0:
            # As in the engine, top-p and min-p cut the list before the temperature applies.
            kept, seen = [], 0.0
            for _, lp in top:
                if seen >= top_p or math.exp(lp - best) < MIN_P:
                    break
                seen += math.exp(lp)
                kept.append((best - lp, math.exp((lp - best) / temperature)))
            total = sum(weight for _, weight in kept)
            expected = sum(g * w for g, w in kept) / total
            variance = sum((g - expected) ** 2 * w for g, w in kept) / total
        steps.append({"gap": gap, "hit": token in known, "best": token == top[0][0], "expected": expected, "variance": variance})
    n = len(steps)
    return {"tokens": n, "mean_excess_gap": sum(s["gap"] - s["expected"] for s in steps) / n,
            "top_k_rate": sum(s["hit"] for s in steps) / n, "best_rate": sum(s["best"] for s in steps) / n}


def main():
    binary, out, *models = sys.argv[1:]
    reference, results = Server(binary, models[0], 18301), {}
    for model in models:
        candidate = Server(binary, model, 18302)
        for name, sampling in SAMPLING.items():
            rows = []
            for seed, prompt in enumerate(PROMPTS):
                ids = reference.post("/tokenize", {"content": prompt, "parse_special": True})["tokens"]
                reply = candidate.post("/completion", {"prompt": ids, "n_predict": TOKENS, "seed": seed,
                                                       "return_tokens": True, "cache_prompt": False, **sampling})
                if len(reply["tokens"]) >= 8:
                    rows.append(score(reference, ids, reply["tokens"], **sampling))
            gaps = sorted(r["mean_excess_gap"] for r in rows)
            summary = {"answers": len(rows), "tokens": sum(r["tokens"] for r in rows),
                       "excess_gap_mean": statistics.fmean(gaps), "excess_gap_sd": statistics.stdev(gaps),
                       "excess_gap_max": gaps[-1], "excess_gap_min": gaps[0],
                       "best_rate": statistics.fmean(r["best_rate"] for r in rows),
                       "top_k_rate": statistics.fmean(r["top_k_rate"] for r in rows)}
            summary = {k: round(v, 4) for k, v in summary.items()}
            results[f"{pathlib.Path(model).stem} {name}"] = {**summary, "per_answer": [round(g, 4) for g in gaps]}
            print(pathlib.Path(model).stem, name, json.dumps(summary), flush=True)
        candidate.stop()
    reference.stop()
    pathlib.Path(out).write_text(json.dumps({"reference": pathlib.Path(models[0]).name, "top_k": TOP_K, "results": results}, indent=1) + "\n")


main()

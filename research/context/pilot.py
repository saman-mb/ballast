"""Cutter-LM offline exercise. Synthetic policy imitation only, never a return label."""
import argparse
from collections import Counter
import json
from pathlib import Path
import random
import shutil
import time

ACTIONS = ("neutral", "defensive", "constructive")
FIELDS = ("trend", "range", "disrupted", "bullish", "bearish", "fear_greed", "macro_window")


def label(trend, ranging, disrupted, bullish, bearish, sentiment, window):
    if window or disrupted:
        return "defensive"
    if sentiment is None or trend + ranging == 0:
        return "neutral"
    if bearish > bullish and sentiment < 40:
        return "defensive"
    if trend > ranging and bullish > bearish and sentiment > 55:
        return "constructive"
    return "neutral"


def parse(text):
    try:
        pairs = json.loads(text, object_pairs_hook=list)
        for action in ACTIONS:
            if pairs == [("action", action)]:
                return action
    except ValueError:
        pass
    return None


def prompt(data):
    return ("Classify paper market context. Prefer neutral for mixed or missing evidence.\n"
            "Return exactly one JSON object with only the action field. Choose neutral, defensive or constructive.\n"
            "User: " + data + "\nReturn ONLY valid JSON.")


def samples():
    rng = random.Random(617)
    groups = {action: {} for action in ACTIONS}
    while min(map(len, groups.values())) < 820:
        size = rng.randint(1, 5)
        disrupted = int(rng.random() < 0.12)
        trend = rng.randint(0, size - disrupted)
        values = [trend, size - disrupted - trend, disrupted, rng.randrange(7),
                  rng.randrange(7), None if rng.random() < 0.1 else rng.randrange(101),
                  rng.random() < 0.12]
        key = json.dumps(dict(zip(FIELDS, values)), separators=(",", ":"))
        action = label(*values)
        if len(groups[action]) < 820:
            groups[action][key] = action
    train, held = {}, {}
    for group in groups.values():
        items = list(group.items())
        rng.shuffle(items)
        held.update(items[:20])
        train.update(items[20:])
    return train, held


def expanded():
    """Reserve a fresh split after inspecting challenge errors, including larger vote counts."""
    excluded = samples()[1] | challenge()
    rng = random.Random(9382)
    groups = {action: {} for action in ACTIONS}
    while min(map(len, groups.values())) < 2100:
        size = rng.randint(0, 6)
        disrupted = rng.randint(0, size) if rng.random() < 0.15 else 0
        trend = rng.randint(0, size - disrupted)
        sentiment = rng.choice([None, 39, 40, 55, 56]) if rng.random() < 0.35 else rng.randrange(101)
        values = [trend, size - disrupted - trend, disrupted, rng.randrange(17),
                  rng.randrange(17), sentiment, rng.random() < 0.12]
        key = json.dumps(dict(zip(FIELDS, values)), separators=(",", ":"))
        action = label(*values)
        if key not in excluded and len(groups[action]) < 2100:
            groups[action][key] = action
    train, held = {}, {}
    for group in groups.values():
        items = list(group.items())
        rng.shuffle(items)
        held.update(items[:100])
        train.update(items[100:])
    return train, held


def blind_cases():
    """New, balanced evaluation with near-ties, boundary sentiment and larger counts."""
    train, held = expanded()
    excluded = train | held | challenge() | samples()[0] | samples()[1]
    groups = {action: {} for action in ACTIONS}
    rng = random.Random(870301)
    while min(map(len, groups.values())) < 100:
        trend = rng.randrange(5)
        bullish = rng.randint(1, 24)
        values = [trend, rng.randrange(6 - trend), int(rng.random() < 0.07),
                  bullish, bullish + rng.choice([-1, 0, 1]),
                  rng.choice([None, 0, 39, 40, 41, 54, 55, 56, 57, 99]), rng.random() < 0.07]
        key = json.dumps(dict(zip(FIELDS, values)), separators=(",", ":"))
        action = label(*values)
        if key not in excluded and len(groups[action]) < 100:
            groups[action][key] = action
    return {k: v for group in groups.values() for k, v in group.items()}


def prepare(directory):
    project = directory / "projects" / "ballast_context"
    if (directory / "artifacts" / "ballast_context" / "data" / "raw.jsonl").exists():
        raise ValueError("Use an isolated Cutter checkout without additional data")
    project.mkdir(parents=True, exist_ok=True)
    for name in ("project.yaml", "action.schema.json"):
        shutil.copyfile(Path(__file__).with_name(name), project / name)
    train, held = expanded()
    held.update(challenge())
    held.update(samples()[1])
    (project / "seeds").mkdir(exist_ok=True)
    for path, examples in [(project / "seeds" / "policy.jsonl", train),
                           (project / "held_out.jsonl", held)]:
        with path.open("w") as output:
            for data, action in examples.items():
                record = {"user_text": data, "category": action, "messages": [
                    {"role": "user", "content": prompt(data)},
                    {"role": "assistant", "content": json.dumps({"action": action})}]}
                print(json.dumps(record), file=output)


def challenge():
    """Different support from training, including empty markets and boundary scores."""
    train, held = samples()
    cases = {}
    for counts in [(0, 0, 0), (3, 0, 0), (2, 2, 0), (2, 1, 2), (0, 3, 0)]:
        for votes in [(0, 0), (16, 0), (0, 16), (12, 12), (11, 10), (10, 11)]:
            for sentiment in (None, 0, 39, 40, 55, 56, 100):
                for window in (False, True):
                    values = (*counts, *votes, sentiment, window)
                    key = json.dumps(dict(zip(FIELDS, values)), separators=(",", ":"))
                    if key not in train and key not in held:
                        cases[key] = label(*values)
    return cases


def acceptable(matrix):
    """Minimum contract exercise. No financial conclusions follow from a pass."""
    for action in ACTIONS:
        count = sum(n for (a, _), n in matrix.items() if a == action)
        if count < 20 or matrix.get((action, action), 0) < 0.9 * count:
            return False
    return not any(n for (_, output), n in matrix.items() if output == "invalid")


def classifier(adapter):
    from mlx_lm import load, generate
    from mlx_lm.sample_utils import make_sampler
    model, tokenizer = load("Qwen/Qwen3-0.6B", adapter_path=adapter)

    def infer(text):
        messages = [{"role": "user", "content": text}]
        tokens = tokenizer.apply_chat_template(messages, add_generation_prompt=True,
                                               enable_thinking=False, tokenize=True)
        raw = generate(model, tokenizer, prompt=getattr(tokens, "input_ids", tokens),
                       sampler=make_sampler(temp=0), max_tokens=24, verbose=False)
        return parse(raw)
    return infer


def evaluate(adapter, stress, blind):
    infer = classifier(adapter)
    matrix = Counter()
    elapsed = []
    held = blind_cases() if blind else challenge() if stress else expanded()[1]
    for data, target in held.items():
        started = time.monotonic()
        matrix[(target, infer(prompt(data)) or "invalid")] += 1
        elapsed.append(round((time.monotonic() - started) * 1000))
    print(json.dumps({"contract_pass": acceptable(matrix), "correct": sum(matrix[a, a] for a in ACTIONS), "n": len(held),
                      "counts": {f"{a} -> {b}": n for (a, b), n in matrix.items()},
                      "p95_ms": sorted(elapsed)[int(0.95 * len(held)) - 1]}, indent=2))


if __name__ == "__main__":
    import os
    os.environ["HF_HUB_OFFLINE"] = "1"
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--prepare", type=Path)
    mode.add_argument("--baseline", action="store_true")
    mode.add_argument("--adapter")
    split = parser.add_mutually_exclusive_group()
    split.add_argument("--challenge", action="store_true")
    split.add_argument("--blind", action="store_true")
    args = parser.parse_args()
    if args.prepare:
        prepare(args.prepare)
    else:
        evaluate(args.adapter, args.challenge, args.blind)

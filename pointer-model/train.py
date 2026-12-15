import argparse
import hashlib
import json
import os
import random
import re
import shutil
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
os.environ.setdefault("HF_HOME", str(HERE / ".cache"))
os.environ.setdefault("TOKENIZERS_PARALLELISM", "false")

import numpy as np
import onnxruntime
import torch
import torch.nn.functional as F
from onnxruntime.quantization import QuantType, quantize_dynamic
from sklearn.linear_model import LogisticRegression
from torch import nn
from transformers import AutoModel, AutoTokenizer

MIN_PRECISION = 0.98
MAX_LATENCY_MS = 20.0
TRADEOFF_TARGETS = (0.995, 0.99, 0.98, 0.95)
LIVE_SPLITS = ("train", "val", "test")
DEFAULT_MODELS = [
    "intfloat/multilingual-e5-small",
    "sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2",
    "intfloat/multilingual-e5-base",
]

TEMPLATE = json.loads((HERE / "template.json").read_text(encoding="utf-8"))
REPLY_SEPARATOR = TEMPLATE["reply_separator"]
CHAIN_MARKER = TEMPLATE["chain_marker"]
EARLIER_SEPARATOR = TEMPLATE["earlier_separator"]
EARLIER_JOINER = TEMPLATE["earlier_joiner"]
EARLIER_COUNT = int(TEMPLATE["earlier_count"])
MAX_LENGTH = int(TEMPLATE["max_length"])
DEVICE = torch.device("cuda" if torch.cuda.is_available() else "cpu")

CODE_BLOCK = re.compile(r"```.*?```", re.S)
ANGLE_LINK = re.compile(r"<https?://[^\s>]+>")
EMOJI = re.compile(r"<a?:[A-Za-z0-9_~]+:[0-9]+>")
MENTION = re.compile(r"<(?:@!?|@&|#)[0-9]+>")
LINK = re.compile(r"https?://\S+")
LINE_BREAK = re.compile(r"\r\n|\r|\n")
SCAN_CHANNEL = re.compile(r"#chan\b")


def normalize(text):
    text = CODE_BLOCK.sub("[code block]", text)
    text = ANGLE_LINK.sub("{link}", text)
    text = EMOJI.sub("{emoji}", text)
    text = MENTION.sub("{name}", text)
    text = LINK.sub("{link}", text)
    lines = [" ".join(line.split()) for line in LINE_BREAK.split(text)]
    return " / ".join(line for line in lines if line)


def model_input(text, replied, chain, earlier=()):
    out = text
    if replied:
        marker = CHAIN_MARKER if chain else ""
        out = f"{text}{marker}{REPLY_SEPARATOR}{replied}"
    earlier = [line for line in earlier if line][:EARLIER_COUNT]
    if earlier:
        out += EARLIER_SEPARATOR + EARLIER_JOINER.join(earlier)
    return out


def label_of(fragment):
    fragment = fragment.strip()
    for name in ("HARD NO", "BORDERLINE", "YES", "NO"):
        if fragment.startswith(name):
            return name
    raise ValueError(f"unknown label: {fragment[:20]}")


def quoted(fragment):
    fragment = fragment.strip()
    if not fragment.startswith("`"):
        raise ValueError("expected a quoted example")
    if fragment.endswith("`") and "`: " not in fragment:
        return fragment[1:-1]
    end = fragment.find("`: ")
    if end < 0:
        raise ValueError("unterminated example")
    return fragment[1:end]


def parse_examples(path):
    examples = []
    section = None
    single_label = None
    pair = None
    title = None
    for number, line in enumerate(Path(path).read_text(encoding="utf-8").splitlines(), 1):
        if line.startswith("## "):
            title = line[3:].strip()
            pair = None
            if title.startswith("Reply pairs"):
                section = "pairs"
            elif title.startswith(("YES", "HARD NO", "NO", "BORDERLINE")):
                section = "singles"
                single_label = label_of(title)
            else:
                section = None
            continue
        if section == "pairs":
            if line.startswith("- replied-to: `"):
                pair = {
                    "text": None,
                    "replied": SCAN_CHANNEL.sub("{name}", quoted(line[len("- replied-to: "):])),
                    "chain": False,
                    "chain_unknown": False,
                    "label": None,
                    "pair": True,
                    "source": f"{Path(path).name}:{number} ({title})",
                }
                examples.append(pair)
            elif line.startswith("  message: `") and pair is not None and pair["text"] is None:
                body = line[len("  message: "):]
                split = body.rfind("` → ")
                if split < 0:
                    raise ValueError("reply pair without a label")
                pair["text"] = SCAN_CHANNEL.sub("{name}", body[1:split])
                pair["label"] = label_of(body[split + 4:])
            elif pair is not None and line.strip() == "chain: to-author":
                pair["chain"] = True
            elif pair is not None and line.strip() == "chain: unknown":
                pair["chain_unknown"] = True
        elif section == "singles" and line.startswith("- `"):
            examples.append({
                "text": SCAN_CHANNEL.sub("{name}", quoted(line[2:])),
                "replied": None,
                "chain": False,
                "chain_unknown": False,
                "label": single_label,
                "pair": False,
                "source": f"{Path(path).name}:{number} ({title})",
            })
    broken = [example for example in examples if example["text"] is None or example["label"] is None]
    if broken:
        raise ValueError(f"{len(broken)} reply pairs have no message line")
    return examples


def parse_export(path):
    examples = []
    for number, line in enumerate(Path(path).read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip():
            continue
        row = json.loads(line)
        label = row.get("label")
        if label not in ("yes", "no"):
            raise ValueError(f"export line {number}: label must be yes or no")
        replied = row.get("replied_to_text") or None
        examples.append({
            "text": row["text"],
            "replied": replied,
            "chain": bool(row.get("reply_to_author")) and replied is not None,
            "chain_unknown": False,
            "label": "YES" if label == "yes" else "NO",
            "pair": replied is not None,
            "source": f"{Path(path).name}:{number} ({row.get('source', 'export')})",
        })
    return examples


def parse_live(path):
    examples = []
    for number, line in enumerate(Path(path).read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip():
            continue
        row = json.loads(line)
        label = row.get("label")
        if label not in ("YES", "HARD NO", "NO", "BORDERLINE"):
            raise ValueError(f"{Path(path).name} line {number}: unknown label {label!r}")
        split = row.get("split")
        if split not in LIVE_SPLITS:
            raise ValueError(f"{Path(path).name} line {number}: split must be one of {', '.join(LIVE_SPLITS)}")
        replied = row.get("replied") or None
        examples.append({
            "text": row["text"],
            "replied": replied,
            "chain": bool(row.get("chain")) and replied is not None,
            "chain_unknown": False,
            "label": label,
            "pair": replied is not None,
            "split": split,
            "day": row.get("day"),
            "earlier": row.get("earlier") or [],
            "easy": bool(row.get("easy")),
            "source": f"{Path(path).name}:{number} ({split})",
        })
    return examples


def prepare(examples):
    usable = []
    for example in examples:
        text = normalize(example["text"])
        replied = normalize(example["replied"]) if example["replied"] else ""
        if not text:
            continue
        usable.append({
            **example,
            "input": model_input(text, replied, example["chain"], [normalize(line) for line in example.get("earlier", ())]),
            "y": 1 if example["label"] == "YES" else 0,
        })
    return usable


def stratified_split(examples, fraction, seed):
    groups = {}
    for example in examples:
        groups.setdefault((example["y"], example["pair"]), []).append(example)
    rng = random.Random(seed)
    taken, kept = [], []
    for key in sorted(groups):
        items = groups[key][:]
        rng.shuffle(items)
        count = max(1, round(len(items) * fraction)) if len(items) > 1 else 0
        taken.extend(items[:count])
        kept.extend(items[count:])
    return kept, taken


class Encoder(nn.Module):
    def __init__(self, body):
        super().__init__()
        self.body = body

    def forward(self, input_ids, attention_mask):
        hidden = self.body(
            input_ids=input_ids,
            attention_mask=attention_mask,
            token_type_ids=torch.zeros_like(input_ids),
        ).last_hidden_state
        mask = attention_mask.unsqueeze(-1).to(hidden.dtype)
        pooled = (hidden * mask).sum(1) / mask.sum(1).clamp(min=1e-9)
        return F.normalize(pooled, dim=-1)


class Scorer(nn.Module):
    def __init__(self, encoder, weight, bias):
        super().__init__()
        self.encoder = encoder
        self.head = nn.Linear(weight.shape[0], 1)
        with torch.no_grad():
            self.head.weight.copy_(torch.tensor(weight, dtype=torch.float32).unsqueeze(0))
            self.head.bias.copy_(torch.tensor([bias], dtype=torch.float32))

    def forward(self, input_ids, attention_mask):
        embedded = self.encoder(input_ids, attention_mask)
        return torch.sigmoid(self.head(embedded)).squeeze(-1)


def encode_batch(tokenizer, texts):
    return tokenizer(texts, padding=True, truncation=True, max_length=MAX_LENGTH, return_tensors="pt")


def on_device(tokenizer, texts):
    batch = encode_batch(tokenizer, texts)
    return batch["input_ids"].to(DEVICE), batch["attention_mask"].to(DEVICE)


def autocast():
    return torch.autocast(device_type=DEVICE.type, dtype=torch.bfloat16, enabled=DEVICE.type == "cuda")


def embed(encoder, tokenizer, texts, batch_size=64):
    encoder.eval()
    chunks = []
    with torch.no_grad():
        for start in range(0, len(texts), batch_size):
            input_ids, attention_mask = on_device(tokenizer, texts[start:start + batch_size])
            chunks.append(encoder(input_ids, attention_mask).float().cpu().numpy())
    return np.concatenate(chunks)


def contrastive_pairs(examples, iterations, rng):
    by_label = {0: [e for e in examples if e["y"] == 0], 1: [e for e in examples if e["y"] == 1]}
    pairs = []
    for _ in range(iterations):
        for example in examples:
            same = rng.choice(by_label[example["y"]])
            other = rng.choice(by_label[1 - example["y"]])
            pairs.append((example["input"], same["input"], 1.0))
            pairs.append((example["input"], other["input"], 0.0))
    rng.shuffle(pairs)
    return pairs


def fine_tune(encoder, tokenizer, examples, iterations, seed, batch_size=16, lr=2e-5):
    rng = random.Random(seed)
    pairs = contrastive_pairs(examples, iterations, rng)
    encoder.body.get_input_embeddings().weight.requires_grad_(False)
    optimizer = torch.optim.AdamW([p for p in encoder.parameters() if p.requires_grad], lr=lr)
    steps = (len(pairs) + batch_size - 1) // batch_size
    warmup = max(1, steps // 10)
    scheduler = torch.optim.lr_scheduler.LambdaLR(
        optimizer, lambda step: min(1.0, (step + 1) / warmup) * max(0.0, (steps - step) / steps)
    )
    encoder.train()
    started = time.time()
    for step in range(steps):
        batch = pairs[step * batch_size:(step + 1) * batch_size]
        left = on_device(tokenizer, [a for a, _, _ in batch])
        right = on_device(tokenizer, [b for _, b, _ in batch])
        target = torch.tensor([t for _, _, t in batch], device=DEVICE)
        with autocast():
            similarity = (encoder(*left) * encoder(*right)).sum(-1)
        loss = F.mse_loss(similarity.float(), target)
        optimizer.zero_grad()
        loss.backward()
        optimizer.step()
        scheduler.step()
        if step % 20 == 0 or step == steps - 1:
            print(f"  step {step + 1}/{steps} loss {loss.item():.4f} ({time.time() - started:.0f} s)", flush=True)


def export(scorer, tokenizer, work, out):
    scorer.to("cpu")
    scorer.eval()
    sample = encode_batch(tokenizer, ["export sample text", "a second, longer export sample text"])
    fp32 = work / "model.fp32.onnx"
    torch.onnx.export(
        scorer,
        (sample["input_ids"], sample["attention_mask"]),
        str(fp32),
        input_names=["input_ids", "attention_mask"],
        output_names=["score"],
        dynamic_axes={
            "input_ids": {0: "batch", 1: "sequence"},
            "attention_mask": {0: "batch", 1: "sequence"},
            "score": {0: "batch"},
        },
        opset_version=17,
        dynamo=False,
    )
    int8 = out / "model.onnx"
    quantize_dynamic(str(fp32), str(int8), weight_type=QuantType.QInt8)
    fast = tokenizer.backend_tokenizer
    fast.enable_truncation(max_length=MAX_LENGTH)
    fast.no_padding()
    fast.save(str(out / "tokenizer.json"))
    return int8


class OnnxScorer:
    def __init__(self, model_path, tokenizer_path):
        from tokenizers import Tokenizer

        options = onnxruntime.SessionOptions()
        options.intra_op_num_threads = 1
        self.session = onnxruntime.InferenceSession(str(model_path), options, providers=["CPUExecutionProvider"])
        self.tokenizer = Tokenizer.from_file(str(tokenizer_path))

    def score(self, text):
        encoding = self.tokenizer.encode(text)
        ids = np.array([encoding.ids], dtype=np.int64)
        mask = np.array([encoding.attention_mask], dtype=np.int64)
        return float(self.session.run(["score"], {"input_ids": ids, "attention_mask": mask})[0][0])

    def scores(self, examples):
        return np.array([self.score(example["input"]) for example in examples])


def pick_threshold(scores, labels, target, minimum_replies):
    order = np.argsort(-scores)
    best = None
    true_positive = 0
    for rank, index in enumerate(order, 1):
        true_positive += labels[index]
        if rank < len(order) and scores[order[rank]] == scores[index]:
            continue
        precision = true_positive / rank
        if rank >= minimum_replies and precision >= target:
            best = float(scores[index])
    if best is None:
        best = float(scores[order[0]]) + 1e-6
    return best


def precision_recall(scores, labels, threshold):
    replied = scores >= threshold
    true_positive = int(np.sum(replied & (labels == 1)))
    replies = int(np.sum(replied))
    positives = int(np.sum(labels == 1))
    precision = true_positive / replies if replies else 0.0
    recall = true_positive / positives if positives else 0.0
    return precision, recall, replies, true_positive


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def stratified_folds(examples, folds, seed):
    groups = {}
    for example in examples:
        groups.setdefault((example["y"], example["pair"]), []).append(example)
    rng = random.Random(seed)
    buckets = [[] for _ in range(folds)]
    offset = 0
    for key in sorted(groups):
        items = groups[key][:]
        rng.shuffle(items)
        for index, item in enumerate(items):
            buckets[(index + offset) % folds].append(item)
        offset += len(items)
    return buckets


def classifier_batches(examples, max_easy, epochs, batch_size, seed):
    rng = random.Random(seed)
    hard = [example for example in examples if not example.get("easy")]
    easy = [example for example in examples if example.get("easy")]
    batches = []
    for _ in range(epochs):
        epoch = hard + (rng.sample(easy, max_easy) if len(easy) > max_easy else easy)
        rng.shuffle(epoch)
        batches.extend(epoch[start:start + batch_size] for start in range(0, len(epoch), batch_size))
    return batches


def train_classifier(encoder, tokenizer, examples, args):
    head = nn.Linear(encoder.body.config.hidden_size, 1).to(DEVICE)
    scale = nn.Parameter(torch.tensor(20.0, device=DEVICE))
    batches = classifier_batches(examples, args.max_easy, args.epochs, args.batch_size, args.seed)
    parameters = [p for p in encoder.parameters() if p.requires_grad] + list(head.parameters()) + [scale]
    optimizer = torch.optim.AdamW(parameters, lr=args.lr, weight_decay=0.01)
    steps = len(batches)
    warmup = max(1, steps // 10)
    scheduler = torch.optim.lr_scheduler.LambdaLR(
        optimizer, lambda step: min(1.0, (step + 1) / warmup) * max(0.0, (steps - step) / steps)
    )
    encoder.train()
    started = time.time()
    for step, batch in enumerate(batches):
        input_ids, attention_mask = on_device(tokenizer, [example["input"] for example in batch])
        target = torch.tensor([float(example["y"]) for example in batch], device=DEVICE)
        with autocast():
            embedded = encoder(input_ids, attention_mask)
        logits = head(embedded.float() * scale).squeeze(-1)
        loss = F.binary_cross_entropy_with_logits(logits, target)
        optimizer.zero_grad()
        loss.backward()
        optimizer.step()
        scheduler.step()
        if step % 50 == 0 or step == steps - 1:
            print(f"  step {step + 1}/{steps} loss {loss.item():.4f} ({time.time() - started:.0f} s)", flush=True)
    weight = (head.weight.detach()[0] * scale.detach()).float().cpu().numpy()
    return weight, float(head.bias.detach()[0])


def fine_tune_subset(examples, max_easy, seed):
    easy = [example for example in examples if example.get("easy")]
    if len(easy) <= max_easy:
        return examples
    keep = set(map(id, random.Random(seed).sample(easy, max_easy)))
    return [example for example in examples if not example.get("easy") or id(example) in keep]


def train_scorer(name, examples, args, directory):
    torch.manual_seed(args.seed)
    tokenizer = AutoTokenizer.from_pretrained(name)
    encoder = Encoder(AutoModel.from_pretrained(name)).to(DEVICE)
    if args.method == "classifier":
        encoder.body.get_input_embeddings().weight.requires_grad_(False)
        weight, bias = train_classifier(encoder, tokenizer, examples, args)
        scorer = Scorer(encoder, weight, bias)
        directory.mkdir(parents=True, exist_ok=True)
        model_path = export(scorer, tokenizer, directory, directory)
        return model_path, OnnxScorer(model_path, directory / "tokenizer.json")
    fine_tune(encoder, tokenizer, fine_tune_subset(examples, args.max_easy, args.seed), args.iterations, args.seed)
    features = embed(encoder, tokenizer, [example["input"] for example in examples])
    head = LogisticRegression(max_iter=2000, C=args.c)
    head.fit(features, np.array([example["y"] for example in examples]))
    scorer = Scorer(encoder, head.coef_[0], float(head.intercept_[0]))
    directory.mkdir(parents=True, exist_ok=True)
    model_path = export(scorer, tokenizer, directory, directory)
    return model_path, OnnxScorer(model_path, directory / "tokenizer.json")


def scores_of(onnx, examples):
    return onnx.scores(examples) if examples else np.array([])


def labels_of(examples):
    return np.array([example["y"] for example in examples])


def oof_threshold(name, train_set, args, candidate_dir):
    buckets = stratified_folds(train_set, args.folds, args.seed + 1)
    calibration = []
    calibration_scores = []
    for fold, bucket in enumerate(buckets):
        print(f"  fold {fold + 1}/{args.folds}", flush=True)
        rest = [example for other, items in enumerate(buckets) if other != fold for example in items]
        fold_dir = candidate_dir / f"fold{fold + 1}"
        _, fold_scorer = train_scorer(name, rest, args, fold_dir)
        calibration.extend(bucket)
        calibration_scores.extend(fold_scorer.scores(bucket))
        del fold_scorer
        shutil.rmtree(fold_dir, ignore_errors=True)
    return calibration, np.array(calibration_scores)


def live_oof(name, train_set, args, candidate_dir):
    live = [example for example in train_set if example.get("day")]
    fixed = [example for example in train_set if not example.get("day")]
    days = sorted({example["day"] for example in live})
    folds = min(args.folds, len(days))
    fold_of = {day: index * folds // len(days) for index, day in enumerate(days)}
    calibration = []
    calibration_scores = []
    for fold in range(folds):
        held = [example for example in live if fold_of[example["day"]] == fold]
        rest = fixed + [example for example in live if fold_of[example["day"]] != fold]
        print(f"  day fold {fold + 1}/{folds} ({len(held)} held out)", flush=True)
        fold_dir = candidate_dir / f"fold{fold + 1}"
        _, fold_scorer = train_scorer(name, rest, args, fold_dir)
        calibration.extend(held)
        calibration_scores.extend(fold_scorer.scores(held))
        del fold_scorer
        shutil.rmtree(fold_dir, ignore_errors=True)
    return calibration, np.array(calibration_scores)


def run_candidate(name, train_set, held_out, borderline, live_val, live_test, args, work):
    print(f"== {name}", flush=True)
    candidate_dir = work / name.replace("/", "__")
    candidate_dir.mkdir(parents=True, exist_ok=True)
    if live_val and args.calibrate == "pooled" and any(example.get("day") for example in train_set):
        oof, oof_scores = live_oof(name, train_set, args, candidate_dir)
        print("  model", flush=True)
        model_path, onnx = train_scorer(name, train_set, args, candidate_dir)
        calibration = oof + live_val
        calibration_scores = np.concatenate([oof_scores, scores_of(onnx, live_val)])
        calibration_note = (
            f"precision target {args.target} on {len(calibration)} live messages "
            f"(day-grouped out-of-fold train plus val split)"
        )
    elif live_val:
        print("  model", flush=True)
        model_path, onnx = train_scorer(name, train_set, args, candidate_dir)
        calibration = live_val
        calibration_scores = scores_of(onnx, live_val)
        calibration_note = f"precision target {args.target} on {len(live_val)} live messages (val split)"
    else:
        calibration, calibration_scores = oof_threshold(name, train_set, args, candidate_dir)
        calibration_note = f"{args.folds}-fold out-of-fold scores on the training split"
        print("  final model", flush=True)
        model_path, onnx = train_scorer(name, train_set, args, candidate_dir)
    calibration_labels = labels_of(calibration)
    threshold = pick_threshold(calibration_scores, calibration_labels, args.target, args.minimum_replies)
    (candidate_dir / "calibration.json").write_text(json.dumps([
        {"source": example["source"], "label": example["label"], "score": float(score)}
        for example, score in zip(calibration, calibration_scores)
    ], indent=1), encoding="utf-8")
    held_scores = scores_of(onnx, held_out)
    held_labels = labels_of(held_out)
    precision, recall, replies, correct = precision_recall(held_scores, held_labels, threshold)
    pair_mask = np.array([example["pair"] for example in held_out])
    pair_precision, pair_recall, pair_replies, _ = precision_recall(
        held_scores[pair_mask], held_labels[pair_mask], threshold
    )
    test_scores = scores_of(onnx, live_test)
    test_labels = labels_of(live_test)
    live = None
    if live_test:
        live_precision, live_recall, live_replies, live_correct = precision_recall(test_scores, test_labels, threshold)
        live = {
            "size": len(live_test),
            "yes": int(np.sum(test_labels == 1)),
            "precision": live_precision,
            "recall": live_recall,
            "replies": live_replies,
            "correct_replies": live_correct,
            "wrong": [
                {"source": example["source"], "label": example["label"], "score": float(score)}
                for example, score in zip(live_test, test_scores)
                if score >= threshold and example["y"] == 0
            ],
        }
        (candidate_dir / "test.json").write_text(json.dumps([
            {"source": example["source"], "label": example["label"], "score": float(score)}
            for example, score in zip(live_test, test_scores)
        ], indent=1), encoding="utf-8")
    border_scores = scores_of(onnx, borderline)
    tradeoff = []
    for target in TRADEOFF_TARGETS:
        level = pick_threshold(calibration_scores, calibration_labels, target, args.minimum_replies)
        level_precision, level_recall, level_replies, _ = precision_recall(held_scores, held_labels, level)
        entry = {
            "target": target,
            "threshold": level,
            "precision": level_precision,
            "recall": level_recall,
            "replies": level_replies,
            "borderline_replied": int(np.sum(border_scores >= level)),
        }
        if live_test:
            live_level = precision_recall(test_scores, test_labels, level)
            entry.update({
                "live_precision": live_level[0],
                "live_recall": live_level[1],
                "live_replies": live_level[2],
            })
        tradeoff.append(entry)
    sample = (held_out or live_test)[:50]
    started = time.time()
    for example in sample:
        onnx.score(example["input"])
    latency = (time.time() - started) / max(1, len(sample)) * 1000
    checks = [precision] + ([live["precision"]] if live else [])
    result = {
        "model": name,
        "model_dir": str(candidate_dir),
        "model_sha256": sha256(model_path),
        "threshold": threshold,
        "precision": min(checks),
        "curated_precision": precision,
        "recall": live["recall"] if live else recall,
        "curated_recall": recall,
        "held_out_size": len(held_out),
        "held_out_yes": int(np.sum(held_labels == 1)),
        "held_out_pairs": int(np.sum(pair_mask)),
        "held_out_replies": replies,
        "held_out_correct_replies": correct,
        "pair_precision": pair_precision,
        "pair_recall": pair_recall,
        "pair_replies": pair_replies,
        "live_test": live,
        "calibration": calibration_note,
        "calibration_size": len(calibration),
        "fit_size": len(train_set),
        "borderline_total": len(borderline),
        "borderline_replied": int(np.sum(border_scores >= threshold)),
        "latency_ms": latency,
        "tradeoff": tradeoff,
    }
    print(json.dumps({key: value for key, value in result.items() if key != "model_dir"}, indent=2), flush=True)
    return result


def main():
    parser = argparse.ArgumentParser(description="Train the chat pointer model and run the launch check.")
    parser.add_argument("--examples", required=True, help="path to scan-data/pointer-examples.md")
    parser.add_argument("--export", action="append", default=[], help="JSONL from the examples export route")
    parser.add_argument("--live", action="append", default=[], help="JSONL of labelled live messages with a train, val or test split")
    parser.add_argument("--max-easy", type=int, default=4000, help="easy negatives used for fine-tuning; the head sees all of them")
    parser.add_argument("--method", choices=("setfit", "classifier"), default="classifier")
    parser.add_argument("--epochs", type=int, default=3)
    parser.add_argument("--batch-size", type=int, default=32)
    parser.add_argument("--lr", type=float, default=3e-5)
    parser.add_argument("--models", default=",".join(DEFAULT_MODELS))
    parser.add_argument("--iterations", type=int, default=2)
    parser.add_argument("--held-out", type=float, default=0.2)
    parser.add_argument("--folds", type=int, default=5)
    parser.add_argument("--target", type=float, default=0.99)
    parser.add_argument("--calibrate", choices=("pooled", "val"), default="pooled", help="pick the threshold on val alone or on val plus day-grouped out-of-fold live train")
    parser.add_argument("--minimum-replies", type=int, default=5)
    parser.add_argument("--c", type=float, default=1.0)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--out", default=str(HERE / "out"))
    parser.add_argument("--work", default=str(HERE / "work"))
    args = parser.parse_args()

    if DEVICE.type == "cpu":
        torch.set_num_threads(max(1, (os.cpu_count() or 2) // 2))
    print(f"device {torch.cuda.get_device_name(DEVICE) if DEVICE.type == 'cuda' else 'cpu'}", flush=True)
    raw = parse_examples(args.examples)
    for path in args.export:
        raw.extend(parse_export(path))
    examples = prepare(raw)
    borderline = [example for example in examples if example["label"] == "BORDERLINE" and not example["chain_unknown"]]
    labelled = [example for example in examples if example["label"] != "BORDERLINE" and not example["chain_unknown"]]
    train_set, held_out = stratified_split(labelled, args.held_out, args.seed)
    live = []
    for path in args.live:
        live.extend(prepare(parse_live(path)))
    borderline += [example for example in live if example["label"] == "BORDERLINE" and example["split"] != "train"]
    live = [example for example in live if example["label"] != "BORDERLINE"]
    live_val = [example for example in live if example["split"] == "val"]
    live_test = [example for example in live if example["split"] == "test"]
    train_set += [example for example in live if example["split"] == "train"]
    print(
        f"examples {len(labelled)} (yes {sum(e['y'] for e in labelled)}, pairs {sum(e['pair'] for e in labelled)}), "
        f"train {len(train_set)}, held out {len(held_out)}, borderline {len(borderline)}, "
        f"live val {len(live_val)} (yes {sum(e['y'] for e in live_val)}), "
        f"live test {len(live_test)} (yes {sum(e['y'] for e in live_test)})",
        flush=True,
    )

    out = Path(args.out)
    work = Path(args.work)
    out.mkdir(parents=True, exist_ok=True)
    work.mkdir(parents=True, exist_ok=True)
    results = [
        run_candidate(name.strip(), train_set, held_out, borderline, live_val, live_test, args, work)
        for name in args.models.split(",")
        if name.strip()
    ]
    fast = [result for result in results if result["latency_ms"] <= MAX_LATENCY_MS] or results
    passing = [result for result in fast if result["precision"] >= MIN_PRECISION]
    pool = passing or fast
    best = max(pool, key=lambda result: (result["recall"], result["precision"]))
    best_dir = Path(best["model_dir"])
    for file_name in ("model.onnx", "tokenizer.json"):
        (out / file_name).write_bytes((best_dir / file_name).read_bytes())
    passed = best["precision"] >= MIN_PRECISION
    metrics = {
        "model": best["model"],
        "model_sha256": sha256(out / "model.onnx"),
        "threshold": best["threshold"],
        "precision": best["precision"],
        "recall": best["recall"],
        "curated_precision": best["curated_precision"],
        "curated_recall": best["curated_recall"],
        "live_test": best["live_test"],
        "held_out_size": best["held_out_size"],
        "held_out_yes": best["held_out_yes"],
        "held_out_pairs": best["held_out_pairs"],
        "held_out_replies": best["held_out_replies"],
        "held_out_correct_replies": best["held_out_correct_replies"],
        "calibration": best["calibration"],
        "pair_precision": best["pair_precision"],
        "pair_recall": best["pair_recall"],
        "borderline_total": best["borderline_total"],
        "borderline_replied": best["borderline_replied"],
        "min_precision": MIN_PRECISION,
        "passed": passed,
        "max_length": MAX_LENGTH,
        "template": TEMPLATE,
        "latency_ms": best["latency_ms"],
        "tradeoff": best["tradeoff"],
        "trained_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "candidates": [
            {key: result[key] for key in ("model", "precision", "recall", "threshold", "borderline_replied", "latency_ms")}
            for result in results
        ],
    }
    (out / "metrics.json").write_text(json.dumps(metrics, indent=2) + "\n", encoding="utf-8")
    print(f"launch check: precision {best['precision']:.3f}, recall {best['recall']:.3f}, "
          f"{'passed' if passed else 'FAILED'}", flush=True)
    if not passed:
        sys.exit(1)


if __name__ == "__main__":
    main()

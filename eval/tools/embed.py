#!/usr/bin/env python
"""
embed.py - Qsql E3 local GPU embedding tool.

Embeds a JSONL file of passages or queries with one of the registered open
embedding models and writes:

  <out>.npy            float32 (N, dim), rows L2-normalised, in input order
  <out>.ids.txt        one id per line, same order
  <out>.meta.json      model / revision / settings / throughput / versions
  <out>.partNNNN.npy   10k-row shards (+ .partNNNN.meta.json) used by --resume

(<out> is --output with a trailing ".npy" stripped.)

Run with the eval venv, e.g.

  eval\\.venv\\Scripts\\python.exe eval\\tools\\embed.py ^
      --model qwen3-0.6b --kind passage --input passages.jsonl --output out\\passages_qwen.npy

The model weights go where HF_HOME says; without it, to Hugging Face's default cache. To
keep them somewhere else on one machine without typing it every time, write it into
eval/local.env (NAME=value lines; the file is not in the repository):

  HF_HOME=D:\\models\\hf-cache
"""
from __future__ import annotations

import os


def _local_settings() -> None:
    """Environment variables this machine keeps in eval/local.env, read before the libraries
    that look at them are imported. What the environment already says wins."""
    path = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "local.env")
    try:
        with open(path, encoding="utf-8-sig") as f:
            lines = f.read().splitlines()
    except FileNotFoundError:
        return
    for line in lines:
        name, sep, value = line.partition("=")
        if sep and name.strip() and not name.lstrip().startswith("#"):
            os.environ.setdefault(name.strip(), value.strip())


_local_settings()
os.environ.setdefault("TOKENIZERS_PARALLELISM", "true")

import argparse
import datetime as _dt
import hashlib
import json
import math
import platform
import sys
import time
from dataclasses import asdict, dataclass
from pathlib import Path

import numpy as np

# --------------------------------------------------------------------------
# Model registry
# --------------------------------------------------------------------------

# Qwen3-Embedding: queries carry a one-sentence task instruction, documents do
# not.  This string is byte-identical to prompts["query"] stored in the
# model's config_sentence_transformers.json (note: no space after "Query:").
QWEN_RETRIEVAL_TASK = "Given a web search query, retrieve relevant passages that answer the query"
QWEN_QUERY_PREFIX = f"Instruct: {QWEN_RETRIEVAL_TASK}\nQuery:"


@dataclass(frozen=True)
class ModelSpec:
    key: str
    repo: str
    dim: int                 # native output dimension
    family: str              # "qwen3" | "nemotron"
    pooling: str             # "last_token" | "mean"
    padding_side: str        # tokenizer padding side used for batching
    query_prefix: str        # prepended to queries (qwen3: instruction; nemotron: chat-template system prefix)
    passage_prefix: str      # prepended to passages ("" = none)
    licence: str
    licence_url: str
    max_context: int
    dim_note: str


MODELS: dict[str, ModelSpec] = {
    "qwen3-0.6b": ModelSpec(
        key="qwen3-0.6b", repo="Qwen/Qwen3-Embedding-0.6B", dim=1024, family="qwen3",
        pooling="last_token", padding_side="left",
        query_prefix=QWEN_QUERY_PREFIX, passage_prefix="",
        licence="Apache-2.0", licence_url="https://www.apache.org/licenses/LICENSE-2.0",
        max_context=32768, dim_note="Matryoshka (MRL): any dim in 32..1024, truncate then re-normalise",
    ),
    "qwen3-4b": ModelSpec(
        key="qwen3-4b", repo="Qwen/Qwen3-Embedding-4B", dim=2560, family="qwen3",
        pooling="last_token", padding_side="left",
        query_prefix=QWEN_QUERY_PREFIX, passage_prefix="",
        licence="Apache-2.0", licence_url="https://www.apache.org/licenses/LICENSE-2.0",
        max_context=32768, dim_note="Matryoshka (MRL): any dim in 32..2560, truncate then re-normalise",
    ),
    "nemotron-1b": ModelSpec(
        key="nemotron-1b", repo="nvidia/Nemotron-3.5-Embed-1B-BF16", dim=2048, family="nemotron",
        pooling="mean", padding_side="right",
        query_prefix="query:", passage_prefix="passage:",
        licence="OpenMDW-1.1", licence_url="https://openmdw.ai/license/1-1/",
        max_context=32768, dim_note="truncate from the end (e.g. keep first 1024 or 512 dims) then re-normalise",
    ),
}


# --------------------------------------------------------------------------
# Small helpers
# --------------------------------------------------------------------------

def log(msg: str) -> None:
    ts = _dt.datetime.now().strftime("%H:%M:%S")
    print(f"[{ts}] {msg}", file=sys.stderr, flush=True)


def die(msg: str, code: int = 2) -> "NoReturn":  # noqa: F821
    log("ERROR: " + msg)
    sys.exit(code)


def fmt_secs(s: float) -> str:
    s = max(0.0, s)
    if s < 90:
        return f"{s:.0f}s"
    m, sec = divmod(int(s), 60)
    h, m = divmod(m, 60)
    return f"{h}h{m:02d}m" if h else f"{m}m{sec:02d}s"


def ids_digest(ids: list[str]) -> str:
    return hashlib.sha1("\n".join(ids).encode("utf-8")).hexdigest()


def read_jsonl(path: Path, id_field: str, text_field: str, limit: int | None):
    ids: list[str] = []
    texts: list[str] = []
    n_empty = 0
    with open(path, "r", encoding="utf-8-sig") as f:
        for lineno, line in enumerate(f, 1):
            line = line.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError as e:
                die(f"{path}:{lineno}: invalid JSON ({e})")
            if not isinstance(obj, dict) or id_field not in obj:
                keys = list(obj)[:10] if isinstance(obj, dict) else type(obj).__name__
                die(f"{path}:{lineno}: missing id field '{id_field}' (found: {keys})")
            text = obj.get(text_field)
            if text is None:
                text = ""
            elif not isinstance(text, str):
                text = str(text)
            if not text.strip():
                n_empty += 1
            ids.append(str(obj[id_field]).replace("\n", " ").replace("\r", " "))
            texts.append(text)
            if limit is not None and len(ids) >= limit:
                break
    return ids, texts, n_empty


def snapshot_revision(repo: str) -> str | None:
    try:
        from huggingface_hub import snapshot_download
        return os.path.basename(snapshot_download(repo, local_files_only=True))
    except Exception:
        return None


# --------------------------------------------------------------------------
# Embedder (plain transformers, following each model card's reference code)
# --------------------------------------------------------------------------

class Embedder:
    def __init__(self, spec: ModelSpec, device: str, dtype_name: str, attn_impl: str | None,
                 self_test: bool = True):
        import torch
        import torch.nn.functional as F
        from transformers import AutoModel, AutoProcessor, AutoTokenizer

        self.torch, self.F = torch, F
        self.spec, self.device = spec, device
        dtype = {"bf16": torch.bfloat16, "fp16": torch.float16, "fp32": torch.float32}[dtype_name]
        self.dtype_name = dtype_name
        t0 = time.time()

        if spec.family == "qwen3":
            # Model card: AutoTokenizer.from_pretrained(repo, padding_side='left'); last-token pooling.
            self.processor = None
            self.tokenizer = AutoTokenizer.from_pretrained(spec.repo, padding_side=spec.padding_side)
            self.add_special_tokens = True          # tokenizer default (appends <|endoftext|>)
        elif spec.family == "nemotron":
            # Model card: AutoProcessor + chat template with the system-role prefix; mean pooling.
            self.processor = AutoProcessor.from_pretrained(spec.repo)
            self.tokenizer = self.processor.tokenizer
            self.tokenizer.padding_side = spec.padding_side
            self.add_special_tokens = None          # calibrated against the reference path below
        else:
            die(f"unknown model family {spec.family}")

        model_kwargs = {"dtype": dtype}
        if attn_impl:
            model_kwargs["attn_implementation"] = attn_impl
        self.model = AutoModel.from_pretrained(spec.repo, **model_kwargs).to(device).eval()
        self.attn_impl = getattr(self.model.config, "_attn_implementation", attn_impl)
        self.revision = getattr(self.model.config, "_commit_hash", None) or snapshot_revision(spec.repo)
        self.bidirectional_fix = 0
        self.special_tokens_note = ""

        if spec.family == "nemotron":
            self.bidirectional_fix = self._force_bidirectional()
            self._calibrate_nemotron_tokenisation()

        n_params = sum(p.numel() for p in self.model.parameters())
        log(f"loaded {spec.repo} rev={self.revision} ({n_params/1e6:.0f}M params, {dtype_name}, "
            f"attn={self.attn_impl}, device={device}) in {time.time()-t0:.1f}s")
        if device.startswith("cuda"):
            log(f"VRAM after load: {torch.cuda.memory_allocated(device)/2**30:.2f} GiB")
        if self_test:
            self._self_test()

    # ---- model-specific plumbing -------------------------------------------------

    def _force_bidirectional(self) -> int:
        """Nemotron-3.5-Embed ships text_config.is_causal=false (bidirectional attention).

        transformers 5.20 honours that when it *materialises* a mask (padded batches) but
        the attention modules still carry a hard-coded is_causal=True, which SDPA/FA2 use
        whenever the mask is skipped (unpadded batch).  Align the modules with the config
        so every batch shape is bidirectional; the self-test below checks the result.
        """
        cfg = self.model.config
        text_cfg = getattr(cfg, "text_config", cfg)
        if getattr(text_cfg, "is_causal", True):
            return 0
        n = 0
        for m in self.model.modules():
            if getattr(m, "is_causal", None) is True:
                m.is_causal = False
                n += 1
        return n

    def _nemotron_conversations(self, texts: list[str], prefix: str):
        return [
            [{"role": "system", "content": prefix},
             {"role": "user", "content": [{"type": "text", "text": t}]}]
            for t in texts
        ]

    def _render_nemotron(self, texts: list[str], prefix: str) -> list[str]:
        convs = self._nemotron_conversations(texts, prefix)
        out = []
        step = 1024
        for i in range(0, len(convs), step):
            chunk = convs[i:i + step]
            rendered = self.processor.apply_chat_template(chunk, tokenize=False)
            if isinstance(rendered, str):  # defensive: single-conversation return type
                rendered = [rendered]
            out.extend(rendered)
        return out

    def _calibrate_nemotron_tokenisation(self) -> None:
        """Make the batched tokenizer call reproduce processor.apply_chat_template(tokenize=True)
        (the model card's reference path) token for token, including BOS handling."""
        sample = "校正用樣本 [test] <x> 123"
        conv = self._nemotron_conversations([sample], self.spec.passage_prefix)[0]
        ref = self.processor.apply_chat_template(conv, tokenize=True, return_dict=True, return_tensors="pt")
        ref_ids = ref["input_ids"][0].tolist()
        rendered = self._render_nemotron([sample], self.spec.passage_prefix)[0]
        for ast in (False, True):
            ids = self.tokenizer(rendered, add_special_tokens=ast)["input_ids"]
            if ids == ref_ids:
                self.add_special_tokens = ast
                break
        else:
            die("nemotron: could not reproduce processor.apply_chat_template tokenisation with a plain "
                f"tokenizer call (ref={ref_ids[:8]}...)")
        bos = self.tokenizer.bos_token_id
        has_bos = bos is not None and len(ref_ids) > 0 and ref_ids[0] == bos
        self.special_tokens_note = (f"add_special_tokens={self.add_special_tokens}, "
                                    f"reference input starts with BOS={has_bos}")
        log(f"nemotron tokenisation calibrated: {self.special_tokens_note}; bidirectional fix applied to "
            f"{self.bidirectional_fix} attention modules")

    # ---- public API ---------------------------------------------------------------

    def prefix_for(self, kind: str) -> str:
        return self.spec.query_prefix if kind == "query" else self.spec.passage_prefix

    def format(self, texts: list[str], kind: str) -> list[str]:
        prefix = self.prefix_for(kind)
        if self.spec.family == "qwen3":
            return [prefix + t for t in texts]
        return self._render_nemotron(texts, prefix)

    def token_lengths(self, formatted: list[str]) -> list[int]:
        out: list[int] = []
        step = 2048
        for i in range(0, len(formatted), step):
            enc = self.tokenizer(formatted[i:i + step], add_special_tokens=self.add_special_tokens,
                                 truncation=False, padding=False, return_attention_mask=False)
            out.extend(len(x) for x in enc["input_ids"])
        return out

    def encode(self, formatted: list[str], max_length: int):
        """Return a float32 (b, native_dim) tensor of L2-normalised embeddings (on self.device)."""
        torch, F = self.torch, self.F
        with torch.inference_mode():
            enc = self.tokenizer(formatted, add_special_tokens=self.add_special_tokens, padding=True,
                                 truncation=True, max_length=max_length, return_tensors="pt").to(self.device)
            hidden = self.model(**enc).last_hidden_state
            mask = enc["attention_mask"]
            if self.spec.pooling == "last_token":
                emb = last_token_pool(hidden, mask)
            else:
                m = mask.unsqueeze(-1).to(hidden.dtype)
                emb = (hidden * m).sum(1) / m.sum(1)
            return F.normalize(emb.float(), p=2, dim=1)

    def _self_test(self) -> None:
        torch = self.torch
        a = "台北 101 是台灣最高的建築物。"
        b = ("這是一段刻意寫得比較長的句子，用來讓同一個批次裡的兩筆資料長度不同，藉此觸發 padding，"
             "確認模型在有 padding 與沒有 padding 時算出的向量一致。")
        fa = self.format([a, b], "passage")
        single = torch.cat([self.encode([fa[0]], 512), self.encode([fa[1]], 512)])
        batched = self.encode(fa, 512)
        if not torch.isfinite(batched).all() or not torch.isfinite(single).all():
            die("self-test: model produced non-finite values")
        cos = (single * batched).sum(-1).tolist()
        norms = batched.norm(dim=-1).tolist()
        if min(cos) < 0.99:
            die(f"self-test failed: single-vs-batched cosine {cos} (padding/attention-mask handling is "
                "inconsistent; refusing to embed)")
        log(f"self-test ok: single-vs-batched cosine {[round(c, 5) for c in cos]}, norms {[round(n, 4) for n in norms]}")


def last_token_pool(last_hidden_states, attention_mask):
    """Verbatim from the Qwen3-Embedding model card."""
    import torch
    left_padding = (attention_mask[:, -1].sum() == attention_mask.shape[0])
    if left_padding:
        return last_hidden_states[:, -1]
    sequence_lengths = attention_mask.sum(dim=1) - 1
    batch_size = last_hidden_states.shape[0]
    return last_hidden_states[torch.arange(batch_size, device=last_hidden_states.device), sequence_lengths]


# --------------------------------------------------------------------------
# Sharded pipeline
# --------------------------------------------------------------------------

def shard_paths(base: Path, s: int) -> tuple[Path, Path]:
    return Path(f"{base}.part{s:04d}.npy"), Path(f"{base}.part{s:04d}.meta.json")


def valid_shard(npy: Path, metap: Path, expect: dict) -> dict | None:
    if not npy.exists() or not metap.exists():
        return None
    try:
        meta = json.loads(metap.read_text(encoding="utf-8"))
        for k, v in expect.items():
            if meta.get(k) != v:
                log(f"resume: shard {npy.name} mismatch on {k!r} ({meta.get(k)!r} != {v!r}); recomputing")
                return None
        arr = np.load(npy, mmap_mode="r")
        if arr.shape != (expect["n"], expect["dim"]) or arr.dtype != np.float32:
            log(f"resume: shard {npy.name} has shape {arr.shape} {arr.dtype}; recomputing")
            return None
        del arr
        return meta
    except Exception as e:  # corrupt / partially written
        log(f"resume: shard {npy.name} unreadable ({e}); recomputing")
        return None


def atomic_save_npy(path: Path, arr: np.ndarray) -> None:
    tmp = path.with_name(path.name + ".tmp")
    with open(tmp, "wb") as f:
        np.save(f, arr)
    os.replace(tmp, path)


def main(argv=None) -> int:
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--model", required=True, choices=sorted(MODELS))
    p.add_argument("--input", required=True, type=Path, help="JSONL file")
    p.add_argument("--id-field", default="passage_id")
    p.add_argument("--text-field", default="text")
    p.add_argument("--kind", required=True, choices=["passage", "query"],
                   help="query applies the model's query instruction/prefix")
    p.add_argument("--output", required=True, type=Path, help="output .npy path")
    p.add_argument("--dim", type=int, default=None, help="truncate to N dims (Matryoshka) and re-normalise")
    p.add_argument("--batch-size", type=int, default=64)
    p.add_argument("--max-length", type=int, default=512, help="max tokens per input (incl. prefix/special tokens)")
    p.add_argument("--limit", type=int, default=None, help="only embed the first N rows")
    p.add_argument("--resume", action="store_true", help="reuse finished shard files")
    p.add_argument("--shard-size", type=int, default=10_000)
    p.add_argument("--device", default="cuda", help="cuda (default), cuda:N, or cpu (explicit opt-in)")
    p.add_argument("--dtype", choices=["bf16", "fp16", "fp32"], default=None,
                   help="default bf16 on CUDA, fp32 on CPU")
    p.add_argument("--attn", default="sdpa", help="attention implementation (sdpa, eager, flash_attention_2)")
    p.add_argument("--log-every", type=float, default=15.0, help="seconds between progress lines")
    p.add_argument("--no-self-test", action="store_true")
    p.add_argument("--cleanup-shards", action="store_true", help="delete .partNNNN files after assembling")
    args = p.parse_args(argv)

    spec = MODELS[args.model]
    out_dim = spec.dim if args.dim is None else args.dim
    if not (1 <= out_dim <= spec.dim):
        die(f"--dim must be in 1..{spec.dim} for {spec.repo}")
    if args.max_length < 8 or args.max_length > spec.max_context:
        die(f"--max-length must be in 8..{spec.max_context} for {spec.repo}")
    if args.batch_size < 1 or args.shard_size < 1:
        die("--batch-size and --shard-size must be >= 1")
    if not args.input.exists():
        die(f"input not found: {args.input}")

    import torch
    device = "cuda:0" if args.device == "cuda" else args.device
    if device.startswith("cuda"):
        if not torch.cuda.is_available():
            die("CUDA is not available to this torch build "
                f"(torch {torch.__version__}, torch.version.cuda={torch.version.cuda}). "
                "Refusing to fall back to CPU silently; pass --device cpu to opt in explicitly.")
        torch.cuda.set_device(device)
        gpu_name = torch.cuda.get_device_name(device)
    elif device == "cpu":
        gpu_name = None
        log("WARNING: running on CPU as requested (--device cpu); this is slow.")
    else:
        die(f"unsupported --device {device!r}")
    dtype_name = args.dtype or ("bf16" if device.startswith("cuda") else "fp32")

    base = args.output
    if base.suffix.lower() == ".npy":
        base = base.with_suffix("")
    final_npy = Path(str(base) + ".npy")
    ids_path = Path(str(base) + ".ids.txt")
    meta_path = Path(str(base) + ".meta.json")
    base.parent.mkdir(parents=True, exist_ok=True)

    t_start = time.time()
    ids, texts, n_empty = read_jsonl(args.input, args.id_field, args.text_field, args.limit)
    n_rows = len(ids)
    if n_rows == 0:
        die(f"no rows read from {args.input}")
    if n_empty:
        log(f"WARNING: {n_empty} rows have empty text (they are embedded as the bare prefix)")
    n_shards = math.ceil(n_rows / args.shard_size)
    log(f"{args.model} ({spec.repo}) kind={args.kind} rows={n_rows} shards={n_shards} "
        f"dim={out_dim}/{spec.dim} max_length={args.max_length} batch={args.batch_size}")

    embedder: Embedder | None = None
    prefix_used = spec.query_prefix if args.kind == "query" else spec.passage_prefix
    truncated = 0
    reused_shards = 0
    computed_rows = 0
    compute_seconds = 0.0
    done_rows = 0
    last_log = time.time()
    peak_vram = 0.0

    for s in range(n_shards):
        lo, hi = s * args.shard_size, min(n_rows, (s + 1) * args.shard_size)
        shard_ids = ids[lo:hi]
        npy_p, meta_p = shard_paths(base, s)
        expect = {
            "n": hi - lo, "dim": out_dim, "repo": spec.repo, "kind": args.kind,
            "max_length": args.max_length, "ids_sha1": ids_digest(shard_ids),
        }
        if args.resume:
            meta = valid_shard(npy_p, meta_p, expect)
            if meta is not None:
                truncated += int(meta.get("truncated", 0))
                reused_shards += 1
                done_rows += hi - lo
                log(f"resume: shard {s+1}/{n_shards} reused ({npy_p.name}, {hi-lo} rows)")
                continue

        if embedder is None:
            embedder = Embedder(spec, device, dtype_name, args.attn, self_test=not args.no_self_test)

        shard_texts = texts[lo:hi]
        formatted = embedder.format(shard_texts, args.kind)
        lengths = np.asarray(embedder.token_lengths(formatted))
        shard_trunc = int((lengths > args.max_length).sum())
        order = np.argsort(-lengths, kind="stable")  # longest first: surfaces OOM immediately
        emb = np.empty((hi - lo, out_dim), dtype=np.float32)

        t_shard = time.time()
        for b0 in range(0, len(order), args.batch_size):
            idx = order[b0:b0 + args.batch_size]
            vec = embedder.encode([formatted[i] for i in idx], args.max_length)
            if out_dim < spec.dim:
                vec = embedder.F.normalize(vec[:, :out_dim], p=2, dim=1)
            if not torch.isfinite(vec).all():
                die(f"non-finite embedding in shard {s} batch starting at {b0} (ids {shard_ids[idx[0]]}...)")
            emb[idx] = vec.cpu().numpy()
            done_rows += len(idx)
            computed_rows += len(idx)
            now = time.time()
            if now - last_log >= args.log_every:
                rate = computed_rows / max(1e-9, compute_seconds + (now - t_shard))
                eta = (n_rows - done_rows) / max(rate, 1e-9)
                vram = f", peak VRAM {torch.cuda.max_memory_allocated(device)/2**30:.2f} GiB" if gpu_name else ""
                log(f"shard {s+1}/{n_shards}: {done_rows}/{n_rows} rows, {rate:.1f} rows/s, ETA {fmt_secs(eta)}{vram}")
                last_log = now
        shard_secs = time.time() - t_shard
        compute_seconds += shard_secs
        truncated += shard_trunc

        atomic_save_npy(npy_p, emb)
        shard_meta = dict(expect, truncated=shard_trunc, seconds=round(shard_secs, 3),
                          rows_per_s=round((hi - lo) / max(shard_secs, 1e-9), 2),
                          max_tokens=int(lengths.max()), mean_tokens=round(float(lengths.mean()), 1),
                          first_id=shard_ids[0], last_id=shard_ids[-1])
        meta_p.write_text(json.dumps(shard_meta, ensure_ascii=False, indent=1), encoding="utf-8")
        log(f"shard {s+1}/{n_shards} done: {hi-lo} rows in {fmt_secs(shard_secs)} "
            f"({shard_meta['rows_per_s']} rows/s), truncated {shard_trunc}, "
            f"tokens max {shard_meta['max_tokens']} mean {shard_meta['mean_tokens']}")

    # ---- assemble ------------------------------------------------------------------
    tmp_final = final_npy.with_name(final_npy.name + ".tmp")
    out = np.lib.format.open_memmap(tmp_final, mode="w+", dtype=np.float32, shape=(n_rows, out_dim))
    for s in range(n_shards):
        lo, hi = s * args.shard_size, min(n_rows, (s + 1) * args.shard_size)
        part = np.load(shard_paths(base, s)[0], mmap_mode="r")
        out[lo:hi] = part
        del part
    out.flush()
    del out
    os.replace(tmp_final, final_npy)
    ids_path.write_text("\n".join(ids) + "\n", encoding="utf-8")

    if gpu_name:
        peak_vram = torch.cuda.max_memory_allocated(device) / 2**30
    elapsed = time.time() - t_start
    import transformers
    meta = {
        "model_key": args.model,
        "model_repo": spec.repo,
        "revision": embedder.revision if embedder else None,
        "dim": out_dim,
        "native_dim": spec.dim,
        "kind": args.kind,
        "instruction": prefix_used,
        "query_prefix": spec.query_prefix,
        "passage_prefix": spec.passage_prefix,
        "pooling": spec.pooling,
        "padding_side": spec.padding_side,
        "max_length": args.max_length,
        "truncated": truncated,
        "rows": n_rows,
        "empty_texts": n_empty,
        "batch_size": args.batch_size,
        "shard_size": args.shard_size,
        "shards": n_shards,
        "shards_reused": reused_shards,
        "rows_computed": computed_rows,
        "elapsed_seconds": round(elapsed, 3),
        "compute_seconds": round(compute_seconds, 3),
        "rows_per_s": round(computed_rows / compute_seconds, 2) if compute_seconds > 0 else None,
        "dtype": dtype_name if embedder else None,
        "attn_implementation": embedder.attn_impl if embedder else None,
        "nemotron_tokenisation": embedder.special_tokens_note if embedder else "",
        "bidirectional_fix_modules": embedder.bidirectional_fix if embedder else 0,
        "device": device,
        "gpu_name": gpu_name,
        "peak_vram_gib": round(peak_vram, 3) if gpu_name else None,
        "torch_version": torch.__version__,
        "torch_cuda": torch.version.cuda,
        "transformers_version": transformers.__version__,
        "python_version": platform.python_version(),
        "input": str(args.input),
        "id_field": args.id_field,
        "text_field": args.text_field,
        "output": str(final_npy),
        "ids_file": str(ids_path),
        "licence": spec.licence,
        "licence_url": spec.licence_url,
        "created": _dt.datetime.now().astimezone().isoformat(timespec="seconds"),
    }
    meta_path.write_text(json.dumps(meta, ensure_ascii=False, indent=1), encoding="utf-8")

    if args.cleanup_shards:
        for s in range(n_shards):
            for pth in shard_paths(base, s):
                try:
                    pth.unlink()
                except FileNotFoundError:
                    pass

    rate = f"{meta['rows_per_s']} rows/s" if meta["rows_per_s"] else "all shards reused"
    log(f"wrote {final_npy} shape=({n_rows}, {out_dim}); truncated {truncated}/{n_rows}; "
        f"{rate}; elapsed {fmt_secs(elapsed)}" + (f"; peak VRAM {peak_vram:.2f} GiB" if gpu_name else ""))
    return 0


if __name__ == "__main__":
    sys.exit(main())

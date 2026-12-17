"""Next-step decider: one encoder pass scores every candidate command.

Input, one sequence:
    <bos> task: … | app: … | last: a ; b ; c <eos> [C] cand 0 [C] cand 1 … <eos>
Each [C] marker's hidden state goes through a small head to one score; a
softmax over the candidates gives the probability of each next command.

The encoder is Laya's multilingual checkpoint (mmBERT-base, Apache-2.0,
convaiinnovations/laya, multilingual/), so German tasks and labels work.
"""

from __future__ import annotations

import json
from pathlib import Path

import torch
from torch import nn

LAYA_REPO = "convaiinnovations/laya"
LAYA_REVISION = "ed6524f5ce8961e6b8dbd25004fa9b8ac8e80ec5"
MARK = "<start_of_turn>"  # an existing special token, used as candidate marker


def laya_dir() -> Path:
    from huggingface_hub import snapshot_download

    return Path(snapshot_download(LAYA_REPO, revision=LAYA_REVISION, allow_patterns=["multilingual/*"]))


def context_text(ex: dict) -> str:
    hist = " ; ".join(ex.get("history") or []) or "none"
    return f"task: {ex['task']} | app: {ex.get('app') or '?'} | last: {hist}"


class NextStep(nn.Module):
    def __init__(self, encoder):
        super().__init__()
        self.encoder = encoder
        h = encoder.config.hidden_size
        self.head = nn.Sequential(nn.Linear(2 * h, h), nn.GELU(), nn.Linear(h, 1))

    def forward(self, input_ids, attention_mask, mark_pos, mark_mask):
        hs = self.encoder(input_ids=input_ids, attention_mask=attention_mask).last_hidden_state
        cls = hs[:, :1, :].expand(-1, mark_pos.shape[1], -1)
        marks = torch.gather(hs, 1, mark_pos.unsqueeze(-1).expand(-1, -1, hs.shape[-1]))
        scores = self.head(torch.cat([marks, cls], -1)).squeeze(-1)
        return scores.masked_fill(~mark_mask, float("-inf"))


def load_base(device="cpu"):
    from safetensors import safe_open
    from transformers import AutoTokenizer, ModernBertConfig, ModernBertModel

    d = laya_dir() / "multilingual"
    tok = AutoTokenizer.from_pretrained(d / "tokenizer")
    cfg = ModernBertConfig(**json.loads((d / "encoder" / "config.json").read_text()))
    enc = ModernBertModel(cfg)
    with safe_open(str(d / "model.safetensors"), "pt") as f:
        state = {k[len("encoder.") :]: f.get_tensor(k) for k in f.keys() if k.startswith("encoder.")}
    missing, unexpected = enc.load_state_dict(state, strict=False)
    if missing:
        raise RuntimeError(f"Laya encoder weights missing: {missing[:5]}")
    return tok, NextStep(enc).to(device)


def encode(tok, ex: dict, max_len: int):
    """Token ids with one marker per candidate; candidates that do not fit are cut."""
    mark_id = tok.convert_tokens_to_ids(MARK)
    ids = (
        [tok.bos_token_id]
        + tok(context_text(ex), add_special_tokens=False)["input_ids"][: max_len // 3]
        + [tok.eos_token_id]
    )
    pos, kept = [], []
    for i, c in enumerate(ex["cands"]):
        cid = tok(c, add_special_tokens=False)["input_ids"][:24]
        if len(ids) + 1 + len(cid) + 1 > max_len:
            break
        pos.append(len(ids))
        ids += [mark_id] + cid
        kept.append(i)
    ids.append(tok.eos_token_id)
    return ids, pos, kept


def collate(tok, batch, max_len: int, device):
    enc = [encode(tok, ex, max_len) for ex in batch]
    L = max(len(e[0]) for e in enc)
    C = max(len(e[1]) for e in enc)
    ids = torch.full((len(batch), L), tok.pad_token_id, dtype=torch.long)
    att = torch.zeros((len(batch), L), dtype=torch.long)
    mpos = torch.zeros((len(batch), C), dtype=torch.long)
    mmask = torch.zeros((len(batch), C), dtype=torch.bool)
    labels = torch.full((len(batch),), -100, dtype=torch.long)
    for b, ((i, p, kept), ex) in enumerate(zip(enc, batch)):
        ids[b, : len(i)] = torch.tensor(i)
        att[b, : len(i)] = 1
        mpos[b, : len(p)] = torch.tensor(p, dtype=torch.long)
        mmask[b, : len(p)] = True
        if ex.get("label") is not None and ex["label"] in kept:
            labels[b] = kept.index(ex["label"])
    return ids.to(device), att.to(device), mpos.to(device), mmask.to(device), labels.to(device), [e[2] for e in enc]

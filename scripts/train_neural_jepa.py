#!/usr/bin/env python3
"""
Local Apple Silicon (MPS) / CUDA / CPU NeuralJEPA trainer for BYBIT-BTC-Strategy-Lab.

Exports causal 35m JEPA features from bars.sqlite3, trains a context encoder
and EMA target encoder ("EMA(ContextEncoder)"), and writes
`neural_jepa_capability.json` matching `neural-jepa-capability-v1`.
"""

import argparse
import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path

import torch
import torch.nn as nn
import torch.nn.functional as F


DEFAULT_RUNTIME_DIR = (
    Path.home() / "Library" / "Application Support" / "Bybit BTC Strategy Lab"
)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


class ContextEncoder(nn.Module):
    def __init__(self, in_dim: int = 11, latent_dim: int = 16):
        super().__init__()
        self.net = nn.Sequential(
            nn.Linear(in_dim, 64),
            nn.GELU(),
            nn.Linear(64, 64),
            nn.GELU(),
            nn.Linear(64, latent_dim),
        )
        self.uncertainty_head = nn.Sequential(
            nn.Linear(latent_dim, 16),
            nn.GELU(),
            nn.Linear(16, 1),
            nn.Sigmoid(),
        )
        # 3 regime logits: [compression, trend, expansion]
        self.regime_head = nn.Linear(latent_dim, 3)
        # 4 counterfactual heads: [entry, exit, exposure_grid, drawdown]
        self.cf_head = nn.Sequential(
            nn.Linear(latent_dim, 4),
            nn.Sigmoid(),
        )

    def forward(self, x: torch.Tensor):
        z = self.net(x)
        unc = self.uncertainty_head(z)
        regime_logits = self.regime_head(z)
        cf = self.cf_head(z)
        return z, unc, regime_logits, cf


class Predictor(nn.Module):
    def __init__(self, latent_dim: int = 16):
        super().__init__()
        self.net = nn.Sequential(
            nn.Linear(latent_dim, 32),
            nn.GELU(),
            nn.Linear(32, latent_dim),
        )

    def forward(self, z: torch.Tensor) -> torch.Tensor:
        return self.net(z)


def regime_to_class(regime: str) -> int:
    if regime == "Compression":
        return 0
    if regime == "Trend":
        return 1
    return 2


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo-root", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--bars-db", type=Path, default=DEFAULT_RUNTIME_DIR / "bars.sqlite3")
    parser.add_argument("--out-dir", type=Path, default=DEFAULT_RUNTIME_DIR)
    parser.add_argument("--epochs", type=int, default=40)
    parser.add_argument("--lr", type=float, default=1e-3)
    args = parser.parse_args()

    if not args.bars_db.exists():
        print(f"bars.sqlite3 not found at {args.bars_db}", file=sys.stderr)
        return 1

    dataset_path = args.out_dir / "jepa_dataset.jsonl"
    print(f"Exporting causal JEPA dataset from {args.bars_db}...")
    subprocess.run(
        [
            "cargo",
            "run",
            "--release",
            "-p",
            "tr-strategy",
            "--example",
            "export_jepa_dataset",
            "--",
            "--bars-db",
            str(args.bars_db),
            "--output",
            str(dataset_path),
            "--symbol",
            "BTCUSDT",
            "--timeframe",
            "35m",
        ],
        cwd=args.repo_root,
        check=True,
    )

    rows = []
    with dataset_path.open("r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                rows.append(json.loads(line))

    if len(rows) < 32:
        print(f"Need at least 32 JEPA rows, got {len(rows)}", file=sys.stderr)
        return 1

    device = torch.device(
        "mps"
        if torch.backends.mps.is_available()
        else ("cuda" if torch.cuda.is_available() else "cpu")
    )
    print(f"Training NeuralJEPA on device={device} with {len(rows)} completed 35m bars...")

    features = torch.tensor(
        [r["latent_vector"] for r in rows], dtype=torch.float32, device=device
    )
    regimes = torch.tensor(
        [regime_to_class(r.get("regime", "Chop")) for r in rows],
        dtype=torch.long,
        device=device,
    )
    # Next-bar latent prediction pairs (strictly causal: x_t -> x_{t+1})
    x_t = features[:-1]
    x_next = features[1:]
    y_regime = regimes[:-1]
    # Proxy drawdown target from absolute return magnitude + range/ATR
    dd_target = (features[:-1, 0].abs() * 2.0 + features[:-1, 1] * 0.05).clamp(0.0, 1.0)

    context_enc = ContextEncoder().to(device)
    target_enc = ContextEncoder().to(device)
    target_enc.load_state_dict(context_enc.state_dict())
    for p in target_enc.parameters():
        p.requires_grad_(False)
    predictor = Predictor().to(device)

    opt = torch.optim.AdamW(
        list(context_enc.parameters()) + list(predictor.parameters()), lr=args.lr
    )
    ema_decay = 0.99

    for epoch in range(1, args.epochs + 1):
        context_enc.train()
        predictor.train()
        z_t, unc, reg_logits, cf = context_enc(x_t)
        z_pred = predictor(z_t)
        with torch.no_grad():
            z_target, _, _, _ = target_enc(x_next)

        jepa_loss = F.smooth_l1_loss(z_pred, z_target)
        reg_loss = F.cross_entropy(reg_logits, y_regime)
        dd_loss = F.mse_loss(cf[:, 3], dd_target)
        # Train uncertainty to track latent prediction error
        pred_err = (z_pred.detach() - z_target).abs().mean(dim=-1, keepdim=True).clamp(0.0, 1.0)
        unc_loss = F.mse_loss(unc, pred_err)

        loss = jepa_loss + 0.25 * reg_loss + 0.25 * dd_loss + 0.25 * unc_loss
        opt.zero_grad()
        loss.backward()
        opt.step()

        with torch.no_grad():
            for p_ctx, p_tgt in zip(context_enc.parameters(), target_enc.parameters()):
                p_tgt.data.mul_(ema_decay).add_(p_ctx.data, alpha=1.0 - ema_decay)

        if epoch in (1, args.epochs // 2, args.epochs):
            print(f"  epoch {epoch:02d}/{args.epochs}: loss={loss.item():.4f} (jepa={jepa_loss.item():.4f})")

    context_enc.eval()
    with torch.no_grad():
        z_last, unc_last, reg_last, cf_last = context_enc(features[-1:])

    latest_ts = int(rows[-1]["decision_ts"])
    record = {
        "schema_version": "neural-jepa-capability-v1",
        "decision_ts": latest_ts,
        "available_ts": latest_ts,
        "latent_vector": [round(float(v), 6) for v in z_last[0].cpu().tolist()],
        "capabilities": {
            "uncertainty": [round(float(unc_last[0, 0].cpu().item()), 6)],
            "regime_logits": [round(float(v), 6) for v in reg_last[0].cpu().tolist()],
            "counterfactual": {
                "entry": round(float(cf_last[0, 0].cpu().item()), 6),
                "exit": round(float(cf_last[0, 1].cpu().item()), 6),
                "exposure_grid": round(float(cf_last[0, 2].cpu().item()), 6),
                "drawdown": round(float(cf_last[0, 3].cpu().item()), 6),
            },
        },
        "provenance": {
            "source_db_sha256": sha256_file(args.bars_db),
            "encoder": "NeuralJEPA",
            "target_encoder": "EMA(ContextEncoder)",
        },
    }

    out_path = args.out_dir / "neural_jepa_capability.json"
    out_path.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote {out_path} (decision_ts={latest_ts}, unc={record['capabilities']['uncertainty'][0]})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

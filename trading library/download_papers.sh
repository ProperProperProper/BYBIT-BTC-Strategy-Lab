#!/usr/bin/env bash
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

echo "Downloading open-access papers into: $SCRIPT_DIR"

UA="Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"

curl -L -f --progress-bar -A "$UA" \
  "https://arxiv.org/pdf/2301.08243" \
  -o "$SCRIPT_DIR/Assran_2023_I-JEPA.pdf" || echo "Failed: Assran_2023_I-JEPA.pdf"

curl -L -f --progress-bar -A "$UA" \
  "https://arxiv.org/pdf/2312.02659" \
  -o "$SCRIPT_DIR/Ackerer_2024_Fundamentals_of_Perpetual_Futures.pdf" || echo "Failed: Ackerer_2024_Fundamentals_of_Perpetual_Futures.pdf"

curl -L -f --progress-bar -A "$UA" \
  "https://openreview.net/pdf?id=BZ5a1r-kVsf" \
  -o "$SCRIPT_DIR/LeCun_2022_Autonomous_Machine_Intelligence_JEPA.pdf" || echo "Failed: LeCun_2022 (openreview.net blocked curl; open in browser)"

echo "Done. Downloaded files:"
ls -lh "$SCRIPT_DIR"/*.pdf 2>/dev/null || echo "No PDFs downloaded."

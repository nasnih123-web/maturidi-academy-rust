#!/bin/sh
# fetch-embedding-model.sh DEST_DIR — download the pinned local_model
# embedding files (P5, ADR-193) and verify them by sha256.
#
# The ONE place the model pins live: the Dockerfile `model` stage and the
# CI `embeddings-parity` job both run this script, so the image and the
# parity check always see byte-identical files. The revision must match
# LOCAL_MODEL_REVISION in rust/app/src/embeddings.rs.
#
# POSIX sh + curl + sha256sum only (runs in debian:bookworm-slim and on
# the GitHub runner). Exits non-zero on any download or hash mismatch.
set -eu

DEST="${1:?usage: fetch-embedding-model.sh DEST_DIR}"
REPO="sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2"
REV="e8f8c211226b894fcb81acc59f3b34ba3efd5f42"
MODEL_SHA256="10f7a088420252b26caf819236ca2c9d2987afd0fc06fec7553b542a5655a05a"
TOKENIZER_SHA256="2c3387be76557bd40970cec13153b3bbf80407865484b209e655e5e4729076b8"
BASE="https://huggingface.co/${REPO}/resolve/${REV}"

mkdir -p "$DEST"
fetch() {
  # $1 = path inside the repo, $2 = file name in DEST, $3 = sha256
  if [ -f "$DEST/$2" ] && echo "$3  $DEST/$2" | sha256sum -c - >/dev/null 2>&1; then
    echo "$2: cached, sha256 ok"
    return 0
  fi
  curl -fsSL --retry 5 --retry-delay 3 --retry-all-errors -o "$DEST/$2.part" "$BASE/$1"
  echo "$3  $DEST/$2.part" | sha256sum -c -
  mv "$DEST/$2.part" "$DEST/$2"
}
fetch onnx/model.onnx model.onnx "$MODEL_SHA256"
fetch tokenizer.json tokenizer.json "$TOKENIZER_SHA256"
printf '%s@%s\n' "$REPO" "$REV" > "$DEST/REVISION"
ls -l "$DEST"

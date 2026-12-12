#!/usr/bin/env bash
# Check the Linux audio backend and the cross-target dependency graph.
set -euo pipefail

usage() {
  echo "usage: $0 linux <target> <binary> | $0 cross" >&2
  exit 2
}

mode=${1:-}
case "$mode" in
  linux)
    target=${2:-}
    binary=${3:-}
    if [ -z "$target" ] || [ -z "$binary" ]; then
      usage
    fi
    if cargo tree -i alsa-sys --target "$target" 2>/dev/null | grep -q 'alsa-sys'; then
      echo "alsa-sys is still in the Linux dependency graph"
      exit 1
    fi
    if ldd "$binary" | grep -q libasound; then
      echo "the Linux binary links libasound"
      exit 1
    fi
    ;;
  cross)
    for target in x86_64-pc-windows-msvc aarch64-apple-darwin; do
      if cargo tree -p player --target "$target" -e normal 2>/dev/null | grep -qE 'pipewire|libspa'; then
        echo "PipeWire leaked into the $target dependency graph"
        exit 1
      fi
    done
    ;;
  *)
    usage
    ;;
esac

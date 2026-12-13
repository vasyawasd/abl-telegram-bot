#!/usr/bin/env bash
set -e
cd "$(dirname "$0")"

if command -v termux-wake-lock &> /dev/null && command -v termux-wake-unlock &> /dev/null; then
    termux-wake-lock
    trap termux-wake-unlock EXIT
fi

cargo run --release --locked

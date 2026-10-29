#!/bin/sh
set -eu

cargo build --release

sv stop ~/.service/johnnie || true

ln -sfn ~/Projects/johnnie ~/.service/johnnie

mkdir -p ~/.local/bin
ln -sf ~/Projects/johnnie/target/release/johnnie-cli ~/.local/bin

sv start ~/.service/johnnie

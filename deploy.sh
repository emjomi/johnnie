#!/bin/sh
set -eu

cargo build --release

sv stop ~/.service/johnnie || true

ln -sf ~/Projects/johnnie/services/johnnie ~/.service
ln -sf ~/Projects/johnnie/services/johnnie-mitmdump ~/.service

mkdir -p ~/.local/bin
ln -sf ~/Projects/johnnie/target/release/johnnie-cli ~/.local/bin

sv start ~/.service/johnnie-mitmdump
sv start ~/.service/johnnie

#!/bin/sh
set -eu

cargo build --release

sv stop ~/.service/johnnie

ln -sf ~/Projects/johnnie/services/johnnie ~/.service

mkdir -p ~/.local/bin
ln -sf ~/Projects/johnnie/target/release/johnnie-cli ~/.local/bin

sv start ~/.service/johnnie

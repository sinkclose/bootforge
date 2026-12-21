#!/usr/bin/env bash
set -euo pipefail

arch=${1:?expected x86_64 or aarch64}
version=${2:?expected a release version}
out=${3:-dist}
case "$arch" in
  x86_64) export PACKAGE_ARCH=amd64 ;;
  aarch64) export PACKAGE_ARCH=arm64 ;;
  *) echo "unsupported architecture: $arch" >&2; exit 1 ;;
esac
export PACKAGE_VERSION="${version#v}"
export BINARY="target/$arch-unknown-linux-musl/release/dildows-deployer"
test -x "$BINARY"
config="target/nfpm-$arch.yaml"
envsubst '$BINARY' < nfpm.yaml > "$config"
mkdir -p "$out"
base="$out/dildows-deployer-linux-$arch"
cp "$BINARY" "$base"
tar -C "$(dirname "$BINARY")" -czf "$base.tar.gz" dildows-deployer
for format in deb rpm archlinux apk; do
  nfpm package --config "$config" --packager "$format" --target "$out/"
done

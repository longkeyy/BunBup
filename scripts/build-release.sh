#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT_DIR/Cargo.toml" | head -1)"
MATRIX_TARGET_DIR="${BUNBUP_TARGET_DIR:-$ROOT_DIR/target/release-matrix}"
WINDOWS_TARGET_DIR="${BUNBUP_WINDOWS_TARGET_DIR:-$ROOT_DIR/target/release-matrix-windows}"
DIST_DIR="${BUNBUP_DIST_DIR:-$ROOT_DIR/dist}"
LINUX_IMAGE_PREFIX="${BUNBUP_LINUX_IMAGE_PREFIX:-bunbup-release-linux}"
ORT_VERSION="${BUNBUP_ORT_VERSION:-1.28.0}"
ORT_CACHE_DIR="${BUNBUP_ORT_CACHE_DIR:-$ROOT_DIR/target/onnxruntime-$ORT_VERSION}"
TARGETS=(
  aarch64-apple-darwin
  x86_64-unknown-linux-gnu
)

build_target() {
  local target="$1"
  case "$target" in
    aarch64-apple-darwin)
      CARGO_TARGET_DIR="$MATRIX_TARGET_DIR" cargo build \
        --manifest-path "$ROOT_DIR/Cargo.toml" --locked --release --target "$target"
      ;;
    x86_64-pc-windows-msvc)
      CARGO_TARGET_DIR="$WINDOWS_TARGET_DIR" cargo xwin build \
        --manifest-path "$ROOT_DIR/Cargo.toml" --locked --release --target "$target"
      mkdir -p "$MATRIX_TARGET_DIR/$target/release"
      cp "$WINDOWS_TARGET_DIR/$target/release/bunbup.exe" "$MATRIX_TARGET_DIR/$target/release/bunbup.exe"
      ;;
    x86_64-unknown-linux-gnu)
      build_linux_target "$target" linux/amd64
      ;;
    aarch64-unknown-linux-gnu)
      build_linux_target "$target" linux/arm64
      ;;
    x86_64-apple-darwin)
      echo "unsupported target: current ONNX Runtime releases no longer ship Intel macOS binaries" >&2
      exit 2
      ;;
    *)
      echo "unsupported target: $target" >&2
      exit 2
      ;;
  esac
  package_target "$target"
}

build_linux_target() {
  local target="$1"
  local platform="$2"
  local architecture="${platform#linux/}"
  local image="$LINUX_IMAGE_PREFIX-$architecture"
  local cargo_home="$ROOT_DIR/target/docker-cargo-home"
  local container_home="$ROOT_DIR/target/docker-home-$architecture"
  # Keep compiled artifacts isolated by libc baseline; Cargo fingerprints do not
  # account for the build container's glibc version.
  local linux_target_dir="$ROOT_DIR/target/release-matrix-debian12-$architecture"
  mkdir -p "$cargo_home" "$container_home" "$linux_target_dir" "$MATRIX_TARGET_DIR/$target/release"
  docker build --platform "$platform" \
    --build-arg RUST_VERSION=1.95 \
    --file "$ROOT_DIR/scripts/Dockerfile.release-linux" \
    --tag "$image" "$ROOT_DIR"
  docker run --rm --platform "$platform" \
    --user "$(id -u):$(id -g)" \
    --env HOME="/work/target/docker-home-$architecture" \
    --env CARGO_HOME=/work/target/docker-cargo-home \
    --env CARGO_TARGET_DIR="/work/target/release-matrix-debian12-$architecture" \
    --env CARGO_BUILD_JOBS="${BUNBUP_BUILD_JOBS:-1}" \
    --env CMAKE_BUILD_PARALLEL_LEVEL="${BUNBUP_CMAKE_BUILD_JOBS:-4}" \
    --volume "$ROOT_DIR:/work" \
    --workdir /work \
    "$image" \
    cargo build --locked --release --target "$target"
  cp "$linux_target_dir/$target/release/bunbup" "$MATRIX_TARGET_DIR/$target/release/bunbup"
}

package_target() {
  local target="$1"
  local extension=""
  if [[ "$target" == *windows* ]]; then
    extension=".exe"
  fi
  local source="$MATRIX_TARGET_DIR/$target/release/bunbup$extension"
  local package_name="bunbup-v$VERSION-$target"
  local package_dir="$DIST_DIR/$package_name"
  test -f "$source"
  rm -rf "$package_dir"
  mkdir -p "$package_dir"
  cp "$source" "$package_dir/bunbup$extension"
  package_onnx_runtime "$target" "$package_dir"
  cp "$ROOT_DIR/README.md" "$package_dir/README.md"
  if [[ "$target" == *linux* ]]; then
    cp "$ROOT_DIR/scripts/bunbup.service" "$package_dir/bunbup.service"
  fi
  if [[ "$target" == *windows* ]]; then
    (cd "$DIST_DIR" && zip -qr "$package_name.zip" "$package_name")
  else
    COPYFILE_DISABLE=1 tar -C "$DIST_DIR" -czf "$DIST_DIR/$package_name.tar.gz" "$package_name"
  fi
  file "$package_dir/bunbup$extension"
}

package_onnx_runtime() {
  local target="$1"
  local package_dir="$2"
  local asset archive extracted primary companion
  case "$target" in
    x86_64-unknown-linux-gnu)
      asset="onnxruntime-linux-x64-$ORT_VERSION.tgz"
      primary="libonnxruntime.so.$ORT_VERSION"
      companion="libonnxruntime_providers_shared.so"
      ;;
    aarch64-unknown-linux-gnu)
      asset="onnxruntime-linux-aarch64-$ORT_VERSION.tgz"
      primary="libonnxruntime.so.$ORT_VERSION"
      companion="libonnxruntime_providers_shared.so"
      ;;
    aarch64-apple-darwin)
      asset="onnxruntime-osx-arm64-$ORT_VERSION.tgz"
      primary="libonnxruntime.$ORT_VERSION.dylib"
      companion="libonnxruntime_providers_shared.dylib"
      ;;
    x86_64-pc-windows-msvc)
      asset="onnxruntime-win-x64-$ORT_VERSION.zip"
      primary="onnxruntime.dll"
      companion="onnxruntime_providers_shared.dll"
      ;;
    *)
      echo "no ONNX Runtime package mapping for $target" >&2
      exit 2
      ;;
  esac

  mkdir -p "$ORT_CACHE_DIR"
  archive="$ORT_CACHE_DIR/$asset"
  if [[ ! -f "$archive" ]]; then
    curl --fail --location --retry 5 --retry-all-errors \
      --output "$archive" \
      "https://github.com/microsoft/onnxruntime/releases/download/v$ORT_VERSION/$asset"
  fi
  extracted="$ORT_CACHE_DIR/${asset%.tgz}"
  extracted="${extracted%.zip}"
  if [[ ! -d "$extracted" ]]; then
    if [[ "$asset" == *.zip ]]; then
      unzip -q "$archive" -d "$ORT_CACHE_DIR"
    else
      tar -xzf "$archive" -C "$ORT_CACHE_DIR"
    fi
  fi

  mkdir -p "$package_dir/lib"
  case "$target" in
    *windows*) cp "$extracted/lib/$primary" "$package_dir/lib/onnxruntime.dll" ;;
    *apple*) cp -L "$extracted/lib/$primary" "$package_dir/lib/libonnxruntime.dylib" ;;
    *) cp -L "$extracted/lib/$primary" "$package_dir/lib/libonnxruntime.so" ;;
  esac
  if [[ -f "$extracted/lib/$companion" ]]; then
    cp -L "$extracted/lib/$companion" "$package_dir/lib/$companion"
  fi
}

write_checksums() {
  shopt -s nullglob
  local artifacts=("$DIST_DIR"/*.tar.gz "$DIST_DIR"/*.zip)
  if ((${#artifacts[@]} > 0)); then
    local names=()
    local artifact
    for artifact in "${artifacts[@]}"; do
      names+=("${artifact##*/}")
    done
    (cd "$DIST_DIR" && shasum -a 256 "${names[@]}" > SHA256SUMS)
  fi
  shopt -u nullglob
}

mkdir -p "$DIST_DIR"
selection="${1:-all}"
if [[ "$selection" == "all" ]]; then
  for target in "${TARGETS[@]}"; do
    build_target "$target"
  done
else
  build_target "$selection"
fi
write_checksums

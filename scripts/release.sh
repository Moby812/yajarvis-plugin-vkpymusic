#!/bin/sh
set -eu

# Сборка Rust-плагина под arm64 и armv7 с помощью cargo-zigbuild.
# Требует: rustup (targets aarch64-unknown-linux-musl, armv7-unknown-linux-musleabihf),
# cargo-zigbuild, zig, jq, zip.
#
# Артефакты: jarvis-plugin-arm64.zip и jarvis-plugin-armv7.zip в корне.

BIN="$(jq -r .main plugin.json)"

pack() {
  target="$1"
  arch="$2"
  out="dist/$arch"
  zipname="jarvis-plugin-$arch.zip"

  cargo zigbuild --release --target "$target"
  rm -rf "$out" "$zipname"
  mkdir -p "$out"
  cp "target/$target/release/$BIN" "$out/$BIN"
  # Бандл-бинарь curl-impersonate (Chrome 110) для авторизации по логину/паролю.
  # Каждая архитектура ожидает свой экземпляр в каталоге curl-impersonate-<arch>/.
  cp "curl-impersonate-$arch/curl_chrome110" "$out/curl_chrome110"
  chmod +x "$out/curl_chrome110"
  # Подставляем правильный arch именно для этого архива!
  jq --arg a "$arch" '.arch = $a' plugin.json > "$out/plugin.json"
  jq -e --arg a "$arch" '.kind == "rust" and .api == 1 and .arch == $a' "$out/plugin.json" >/dev/null
  (cd "$out" && zip -r "../../$zipname" .)
  echo "built $zipname"
}

pack aarch64-unknown-linux-musl arm64
pack armv7-unknown-linux-musleabihf armv7
#!/bin/sh
set -eu

# Сборка Rust-плагина под arm64 с помощью cargo-zigbuild.
# Требует: rustup (target aarch64-unknown-linux-musl), cargo-zigbuild, zig, jq, zip.
#
# Артефакт: jarvis-plugin-arm64.zip в корне.
#
#   scripts/release.sh            # собрать arm64 (по умолчанию)

BIN="$(jq -r .main plugin.json)"

# Корень репозитория: scripts/ лежит прямо в корне, скрипт может быть вызван
# из любого каталога.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

pack() {
  target="$1"
  arch="$2"
  out="dist/$arch"
  zipname="jarvis-plugin-$arch.zip"

  # Если бандла ещё нет — скачиваем готовый статический (musl) бинарь автоматически.
  if [ ! -f "curl-impersonate-$arch/curl_chrome110" ] \
     || [ ! -f "curl-impersonate-$arch/curl-impersonate" ]; then
    if ! "$ROOT/scripts/fetch_curl.sh" "$arch"; then
      echo "WARN: не удалось автоматически получить curl-impersonate для $arch — архив будет без авторизации по логину/паролю" >&2
    fi
  fi

  cargo zigbuild --release --target "$target"
  rm -rf "$out" "$zipname"
  mkdir -p "$out"
  cp "target/$target/release/$BIN" "$out/$BIN"
  # Бандл curl-impersonate (Chrome 110) для авторизации по логину/паролю.
  # Нужны ОБА файла: curl_chrome110 — это shell-обёртка, которая вызывает
  # curl-impersonate из того же каталога. Каждая архитектура ожидает свой
  # экземпляр в каталоге curl-impersonate-<arch>/. Если их нет — предупреждаем
  # и собираем архив без них (войд по логину/паролю тогда работать не будет,
  # только готовый токен).
  if [ -f "curl-impersonate-$arch/curl_chrome110" ] && [ -f "curl-impersonate-$arch/curl-impersonate" ]; then
    cp "curl-impersonate-$arch/curl_chrome110" "$out/curl_chrome110"
    cp "curl-impersonate-$arch/curl-impersonate" "$out/curl-impersonate"
    chmod +x "$out/curl_chrome110" "$out/curl-impersonate"
  else
    echo "WARN: нет curl-impersonate-$arch/ (нужны curl_chrome110 и curl-impersonate) — архив без авторизации по логину/паролю"
  fi
  # Подставляем правильный arch именно для этого архива!
  jq --arg a "$arch" '.arch = $a' plugin.json > "$out/plugin.json"
  jq -e --arg a "$arch" '.kind == "rust" and .api == 1 and .arch == $a' "$out/plugin.json" >/dev/null
  (cd "$out" && zip -r "../../$zipname" .)
  echo "built $zipname"
}

# Сборка arm64: не прерываем скрипт при сбое, но сообщаем о нём.
if pack "aarch64-unknown-linux-musl" "arm64"; then
  :
else
  echo "WARN: сборка arm64 не удалась" >&2
  exit 1
fi
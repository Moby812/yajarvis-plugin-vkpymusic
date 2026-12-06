#!/bin/sh
set -eu

# Сборка Rust-плагина под arm64 и armv7 с помощью cargo-zigbuild.
# Требует: rustup (targets aarch64-unknown-linux-musl, armv7-unknown-linux-musleabihf),
# cargo-zigbuild, zig, jq, zip.
#
# Артефакты: jarvis-plugin-arm64.zip и jarvis-plugin-armv7.zip в корне.
#
# По умолчанию собираются обе архитектуры. Можно выбрать одну/несколько:
#   scripts/release.sh            # arm64 + armv7
#   scripts/release.sh arm64      # только arm64
#   scripts/release.sh armv7      # только armv7
#   scripts/release.sh arm64 armv7
#
# Если сборка одной архитектуры падает (например, zig из snap не может писать
# в системные каталоги под armv7) — остальные продолжают сборку, и скрипт в конце
# вернёт ненулевой код.

BIN="$(jq -r .main plugin.json)"

# Корень репозитория: scripts/ лежит прямо в корне, скрипт может быть вызван
# из любого каталога.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

# Архитектуры из аргументов или по умолчанию обе.
if [ "$#" -gt 0 ]; then
  ARCHES="$*"
else
  ARCHES="arm64 armv7"
fi

pack() {
  target="$1"
  arch="$2"
  out="dist/$arch"
  zipname="jarvis-plugin-$arch.zip"

  # Если бандла ещё нет — пытаемся скачать готовый бинарь автоматически.
  # Для arm64 fetch_curl.sh работает «из коробки»; для armv7 готового musl-бинаря
  # нет, поэтому это предупреждение (архив соберётся без авторизации по паролю).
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

failed=0
for arch in $ARCHES; do
  case "$arch" in
    arm64) target="aarch64-unknown-linux-musl" ;;
    armv7) target="armv7-unknown-linux-musleabihf" ;;
    *) echo "Неизвестная архитектура: $arch (ожидалось arm64 или armv7)" >&2; exit 1 ;;
  esac
  if pack "$target" "$arch"; then
    :
  else
    echo "WARN: сборка $arch не удалась, продолжаем" >&2
    failed=1
  fi
done

exit $failed
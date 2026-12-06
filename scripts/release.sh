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
    # Обрезаем отладочную информацию из бинаря. Иначе в архив попадёт полный
    # бинарь (~32 МБ), который не влезает в лимит колонки.
    strip_bin() {
      rm -f "$out/curl-impersonate.stripped"
      if "$1" "$out/curl-impersonate" "$out/curl-impersonate.stripped" 2>"$out/zig-err.log"; then
        if [ -s "$out/curl-impersonate.stripped" ]; then
          mv -f "$out/curl-impersonate.stripped" "$out/curl-impersonate"
          echo "Сжато бинарём: $1"
          rm -f "$out/zig-err.log"
          return 0
        fi
      fi
      return 1
    }
    stripped=0
    # zig objcopy — двухсловная команда, обрабатываем отдельно (strip_bin ждёт один
    # исполняемый файл). zig есть у всех, кто собирает через cargo-zigbuild, и умеет
    # strip-ить aarch64 ELF на любом хосте.
    if command -v zig >/dev/null 2>&1; then
      rm -f "$out/curl-impersonate.stripped"
      if zig objcopy --strip-all "$out/curl-impersonate" "$out/curl-impersonate.stripped" 2>"$out/zig-err.log" \
         && [ -s "$out/curl-impersonate.stripped" ]; then
        mv -f "$out/curl-impersonate.stripped" "$out/curl-impersonate"
        echo "Сжато бинарём: zig objcopy"
        rm -f "$out/zig-err.log"
        stripped=1
      fi
    fi
    if [ "$stripped" -eq 0 ]; then
      for tool in aarch64-linux-gnu-strip aarch64-none-linux-gnu-strip llvm-strip; do
        if command -v "$tool" >/dev/null 2>&1 && strip_bin "$tool"; then
          stripped=1
          break
        fi
      done
    fi
    if [ "$stripped" -eq 0 ]; then
      echo "WARN: не удалось обрезать бинарь curl-impersonate — останется полным (~32 МБ)." >&2
      if [ -s "$out/zig-err.log" ]; then
        echo "      Ошибка инструмента: $(head -c 300 "$out/zig-err.log")" >&2
      fi
      echo "      На Linux установите binutils-aarch64-linux-gnu (даёт aarch64-linux-gnu-strip)." >&2
    fi
    # Никогда не оставляем временные файлы, чтобы они не попали в zip.
    rm -f "$out/curl-impersonate.stripped" "$out/zig-err.log"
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
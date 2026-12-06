#!/bin/sh
set -eu

# Скачивание готового бинаря curl-impersonate (Chrome 110) для авторизации по
# логину/паролю и установка его в каталог curl-impersonate-<arch>/.
#
# Использование:
#   scripts/fetch_curl.sh arm64        # скачает статический musl-бинарь под arm64
#   scripts/fetch_curl.sh armv7        # (попытка) musl под armv7
#
# В каталог попадут ОБА файла, которые ожидает сборка:
#   curl-impersonate-<arch>/curl-impersonate   — статический бинарь
#   curl-impersonate-<arch>/curl_chrome110     — shell-обёртка (вызывает бинарь)

# Версия релиза форка lexiforest/curl-impersonate, откуда берём бинарь.
VER="v2.3.3"
BASE="https://github.com/lexiforest/curl-impersonate/releases/download/$VER"

arch="${1:-arm64}"

case "$arch" in
  arm64)
    asset="curl-impersonate-$VER.aarch64-linux-musl.tar.gz"
    dir="curl-impersonate-arm64"
    ;;
  armv7)
    # У форка нет musl-версии под armv7 (только glibc). Единого бинаря для
    # musl здесь нет, поэтому честно сообщаем, что автоматическая установка
    # недоступна. Собрать вручную можно через официальный zig-кросс (см. release.yml).
    echo "Ошибка: для armv7 готового musl-бинаря в релизах форка нет." >&2
    echo "Собирайте вручную через zig-кросс (пример в .github/workflows/release.yml) или соберите архив без авторизации по логину/паролю." >&2
    exit 1
    ;;
  *)
    echo "Неизвестная архитектура: $arch (ожидалось arm64 или armv7)" >&2
    exit 1
    ;;
esac

# Скрипт запускается из корня репозитория. Определим корень по расположению файла.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

echo "Скачивание $asset ..."
curl -sSL -A "fetch-curl-impersonate" -o /tmp/fetch-curl.tgz "$BASE/$asset"

mkdir -p "$ROOT/$dir"
# В архиве лежат файлы в корне без префикса './': распаковываем только нужные два.
tar xzf /tmp/fetch-curl.tgz -C "$ROOT/$dir" curl-impersonate curl_chrome110
chmod +x "$ROOT/$dir/curl-impersonate" "$ROOT/$dir/curl_chrome110"
rm -f /tmp/fetch-curl.tgz

# Обрезаем отладочную информацию: готовый бинарь из релиза форка лежит
# 'not stripped' (~32 МБ). Strip уменьшает его в разы, что критично для колонки.
# Приоритет — zig objcopy: он есть у всех, кто собирает через cargo-zigbuild,
# и умеет strip-ить aarch64 ELF на любом хосте. Дальше — классические инструменты.
strip_ok=0
if command -v zig >/dev/null 2>&1; then
  # objcopy не любит один и тот же файл на входе и выходе — используем temp.
  if zig objcopy --strip-all "$ROOT/$dir/curl-impersonate" "$ROOT/$dir/curl-impersonate.stripped" 2>/dev/null \
     && [ -f "$ROOT/$dir/curl-impersonate.stripped" ]; then
    mv -f "$ROOT/$dir/curl-impersonate.stripped" "$ROOT/$dir/curl-impersonate"
    echo "Сжато бинарём: zig objcopy"
    strip_ok=1
  fi
fi
if [ "$strip_ok" -eq 0 ]; then
  for tool in llvm-strip aarch64-linux-gnu-strip aarch64-none-linux-gnu-strip strip; do
    if command -v "$tool" >/dev/null 2>&1; then
      if "$tool" "$ROOT/$dir/curl-impersonate" 2>/dev/null; then
        echo "Сжато бинарём: $tool"
        strip_ok=1
        break
      fi
    fi
  done
fi
if [ "$strip_ok" -eq 0 ]; then
  echo "WARN: не нашли способ обрезать бинарь aarch64 — он останется полным (~32 МБ)." >&2
  echo "      Установите llvm (apt install llvm) или binutils-aarch64-linux-gnu и пересоберите." >&2
fi
=======

echo "Установлено: $dir/curl-impersonate и $dir/curl_chrome110"
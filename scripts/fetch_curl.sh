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

echo "Установлено: $dir/curl-impersonate и $dir/curl_chrome110"
#!/bin/sh
set -eu

case "$(uname -s):$(uname -m)" in
    Linux:x86_64) platform=linux-amd64 ;;
    Linux:aarch64|Linux:arm64) platform=linux-arm64 ;;
    Darwin:arm64) platform=macos-arm64 ;;
    *) printf '%s\n' 'RUA supports Linux amd64 and arm64, and macOS arm64.' >&2; exit 1 ;;
esac

repository=https://github.com/Hebbian-Robotics/rua/releases
release_path=latest/download
if [ -n "${RUA_VERSION:-}" ]; then
    case "$RUA_VERSION" in
        v[0-9]*) ;;
        *) printf '%s\n' 'Set RUA_VERSION to a published release tag in the form vMAJOR.MINOR.PATCH.' >&2; exit 1 ;;
    esac
    case "$RUA_VERSION" in
        *[!a-zA-Z0-9.-]*) printf '%s\n' 'Invalid RUA_VERSION.' >&2; exit 1 ;;
    esac
    release_path=download/$RUA_VERSION
fi

install_root=${RUA_INSTALL_DIR:-"$HOME/.local/share/rua"}
bin_directory=${RUA_BIN_DIR:-"$HOME/.local/bin"}
mkdir -p "$install_root" "$bin_directory"
install_root=$(cd "$install_root" && pwd -P)
bin_directory=$(cd "$bin_directory" && pwd -P)
if [ -e "$bin_directory/rua" ] && [ ! -L "$bin_directory/rua" ]; then
    printf 'Move the existing %s before installing RUA.\n' "$bin_directory/rua" >&2
    exit 1
fi

lock=$install_root/.install-lock
if ! mkdir "$lock" 2>/dev/null; then
    printf 'Another RUA install is using %s.\n' "$install_root" >&2
    exit 1
fi
trap 'rmdir "$lock"' EXIT
work=$(mktemp -d "$install_root/.install.XXXXXXXX")
trap 'rm -rf "$work"; rmdir "$lock"' EXIT
trap 'exit 1' HUP INT TERM
archive=rua-$platform.tar.gz
for filename in "$archive" "$archive.sha256"; do
    curl --fail --silent --show-error --location --proto '=https' \
        "$repository/$release_path/$filename" -o "$work/$filename"
done
read -r digest filename < "$work/$archive.sha256"
case "$digest" in
    ''|*[!0-9a-f]*) printf '%s\n' 'Invalid release digest.' >&2; exit 1 ;;
esac
if [ "${#digest}" -ne 64 ] || [ "$filename" != "$archive" ]; then
    printf '%s\n' 'Invalid RUA checksum file.' >&2
    exit 1
fi
(
    cd "$work"
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s  %s\n' "$digest" "$archive" | sha256sum -c -
    else
        printf '%s  %s\n' "$digest" "$archive" | shasum -a 256 -c -
    fi
)
destination=$install_root/$digest
if [ ! -d "$destination" ]; then
    mkdir "$work/bundle"
    tar -xzf "$work/$archive" -C "$work/bundle"
    "$work/bundle/bin/rua" --version
    mv "$work/bundle" "$destination"
fi
# Record the shortcut for in-place upgrades of installer-managed bundles.
# The private staging launcher and package managers never create this receipt.
printf '%s\n' "$bin_directory" > "$work/bin-directory"
mv "$work/bin-directory" "$destination/.rua-bin-directory"
ln -sfn "$destination/bin/rua" "$bin_directory/rua"
printf 'Installed RUA at %s.\n' "$bin_directory/rua"
case ":$PATH:" in
    *":$bin_directory:"*) ;;
    *) printf 'Add %s to PATH to run rua.\n' "$bin_directory" ;;
esac

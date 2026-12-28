#!/bin/bash
# Install the pinned dioxus-cli (the `dx` binary) used by build.sh.
#
# Skips the install when `dx --version` already reports the pinned version.
# Otherwise installs a prebuilt binary with cargo-binstall, bootstrapping
# cargo-binstall from its official installer or a prebuilt release when it
# is missing. Falls back to `cargo install` only if binstall cannot install
# the pinned version.
#
# Intended to run from the repo root on Render (via build.sh) and in Cursor
# cloud-agent setup (via .cursor/environment.json). Does not assume
# cargo-binstall, unzip, or a preinstalled dx. curl or wget is used to
# bootstrap binstall; cargo is required for the source fallback.

set -euo pipefail

REQUIRED_DX_VERSION="0.7.3"
BINSTALL_INSTALLER_URL="https://raw.githubusercontent.com/cargo-bins/cargo-binstall/main/install-from-binstall-release.sh"
BINSTALL_RELEASE_URL="https://github.com/cargo-bins/cargo-binstall/releases/latest/download"

refresh_cargo_path() {
  local cargo_home="${CARGO_HOME:-${HOME:-}/.cargo}"
  if [ -n "$cargo_home" ] && [ -d "$cargo_home/bin" ]; then
    case ":$PATH:" in
      *":$cargo_home/bin:"*) ;;
      *) export PATH="$cargo_home/bin:$PATH" ;;
    esac
  fi
}

current_dx_version() {
  local output
  if ! command -v dx >/dev/null 2>&1; then
    printf '%s' ""
    return 0
  fi
  # build.sh reads the second field of `dx --version`. Keep that parsing.
  if ! output="$(dx --version 2>/dev/null)"; then
    printf '%s' ""
    return 0
  fi
  printf '%s\n' "$output" | awk 'NR==1 { print $2; exit }'
}

fetch_url() {
  local url="$1" dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -L --proto '=https' --tlsv1.2 -fsS --retry 5 --retry-delay 2 -o "$dest" "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$dest" "$url"
  else
    echo "Neither curl nor wget is available to download $url" >&2
    return 1
  fi
}

install_binstall_binary() {
  local src="$1"
  local cargo_home="${CARGO_HOME:-${HOME:-}/.cargo}"
  local dest="$cargo_home/bin"
  if [ -z "$cargo_home" ]; then
    echo "CARGO_HOME and HOME are unset; cannot install cargo-binstall." >&2
    return 1
  fi
  mkdir -p "$dest"
  cp "$src" "$dest/cargo-binstall"
  chmod 0755 "$dest/cargo-binstall"
}

install_binstall_prebuilt() {
  local os machine target url work archive bin
  os="$(uname -s)"
  machine="$(uname -m)"
  case "$os" in
    Linux)
      case "$machine" in
        armv7l) machine="armv7" ;;
        riscv64) machine="riscv64gc" ;;
      esac
      target="${machine}-unknown-linux-musl"
      if [ "$machine" = "armv7" ]; then
        target="${target}eabihf"
      fi
      url="${BINSTALL_RELEASE_URL}/cargo-binstall-${target}.tgz"
      ;;
    Darwin)
      url="${BINSTALL_RELEASE_URL}/cargo-binstall-universal-apple-darwin.zip"
      ;;
    *)
      echo "No prebuilt cargo-binstall archive for ${os} ${machine}." >&2
      return 1
      ;;
  esac

  work="$(mktemp -d)"
  if [ "$os" = "Darwin" ]; then
    archive="$work/cargo-binstall.zip"
    if ! fetch_url "$url" "$archive"; then
      rm -rf "$work"
      return 1
    fi
    if ! command -v unzip >/dev/null 2>&1; then
      echo "unzip is required to extract the macOS cargo-binstall archive." >&2
      rm -rf "$work"
      return 1
    fi
    if ! unzip -q "$archive" -d "$work"; then
      rm -rf "$work"
      return 1
    fi
  else
    archive="$work/cargo-binstall.tgz"
    if ! fetch_url "$url" "$archive"; then
      rm -rf "$work"
      return 1
    fi
    if ! tar -xzf "$archive" -C "$work"; then
      rm -rf "$work"
      return 1
    fi
  fi

  bin="$(find "$work" -type f -name cargo-binstall -print -quit)"
  if [ -z "$bin" ]; then
    echo "cargo-binstall binary was not in the prebuilt archive." >&2
    rm -rf "$work"
    return 1
  fi
  chmod 0755 "$bin"
  if ! "$bin" --self-install; then
    if ! "$bin" -y --force cargo-binstall; then
      if ! install_binstall_binary "$bin"; then
        rm -rf "$work"
        return 1
      fi
    fi
  fi
  rm -rf "$work"
}

bootstrap_binstall() {
  local script
  refresh_cargo_path
  if command -v cargo-binstall >/dev/null 2>&1; then
    return 0
  fi

  echo "cargo-binstall not found. Bootstrapping it..."
  if command -v curl >/dev/null 2>&1; then
    script="$(mktemp)"
    if fetch_url "$BINSTALL_INSTALLER_URL" "$script" && bash "$script"; then
      rm -f "$script"
      refresh_cargo_path
      if command -v cargo-binstall >/dev/null 2>&1; then
        return 0
      fi
      echo "Official cargo-binstall installer did not put cargo-binstall on PATH."
    else
      echo "Official cargo-binstall installer failed."
      rm -f "$script"
    fi
  else
    echo "curl is not available, so the official cargo-binstall installer cannot run."
  fi

  echo "Installing cargo-binstall from its prebuilt GitHub release..."
  if ! install_binstall_prebuilt; then
    return 1
  fi
  refresh_cargo_path
  command -v cargo-binstall >/dev/null 2>&1
}

ensure_cargo() {
  local cargo_home
  if command -v cargo >/dev/null 2>&1; then
    return 0
  fi
  echo "cargo is not installed. Installing rustup..."
  if ! command -v curl >/dev/null 2>&1 && ! command -v wget >/dev/null 2>&1; then
    echo "Cannot install rustup without curl or wget." >&2
    return 1
  fi
  if command -v curl >/dev/null 2>&1; then
    curl --proto '=https' --tlsv1.2 -fsS https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.88.0 --component rustfmt,rust-analyzer
  else
    wget -q -O - https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.88.0 --component rustfmt,rust-analyzer
  fi
  cargo_home="${CARGO_HOME:-${HOME:-}/.cargo}"
  if [ -f "$cargo_home/env" ]; then
    # shellcheck disable=SC1090
    . "$cargo_home/env"
  fi
  refresh_cargo_path
  command -v cargo >/dev/null 2>&1
}

install_dx_with_binstall() {
  # Compile is disabled so a missing prebuilt binary fails quickly and the
  # caller can run the existing `cargo install` fallback itself.
  # `--dns system` uses the OS resolver. cargo-binstall's default resolver
  # fails in some containers, including hosted build environments.
  local args=(dioxus-cli@"$REQUIRED_DX_VERSION" --no-confirm --force --disable-strategies compile --dns system)
  if command -v cargo >/dev/null 2>&1; then
    cargo binstall "${args[@]}"
  else
    cargo-binstall "${args[@]}"
  fi
}

install_dx_from_source() {
  echo "Falling back to cargo install dioxus-cli --version $REQUIRED_DX_VERSION --locked --force"
  cargo install dioxus-cli --version "$REQUIRED_DX_VERSION" --locked --force
}

refresh_cargo_path

installed="$(current_dx_version)"
if [ "$installed" = "$REQUIRED_DX_VERSION" ]; then
  echo "dx $REQUIRED_DX_VERSION already installed."
  exit 0
fi

echo "dx version $REQUIRED_DX_VERSION required, found '${installed:-not installed}'. Installing..."

if ! ensure_cargo; then
  echo "Error: cargo is required to install dx $REQUIRED_DX_VERSION." >&2
  exit 1
fi

if bootstrap_binstall && install_dx_with_binstall; then
  refresh_cargo_path
  hash -r || true
  installed="$(current_dx_version)"
  if [ "$installed" = "$REQUIRED_DX_VERSION" ]; then
    echo "Installed dx $installed with cargo-binstall."
    exit 0
  fi
  echo "cargo-binstall did not leave dx $REQUIRED_DX_VERSION on PATH (found '${installed:-not installed}')."
else
  echo "cargo-binstall could not install dioxus-cli@$REQUIRED_DX_VERSION."
fi

install_dx_from_source
refresh_cargo_path
hash -r || true
installed="$(current_dx_version)"
if [ "$installed" != "$REQUIRED_DX_VERSION" ]; then
  echo "Error: dx version $REQUIRED_DX_VERSION is required, but found '${installed:-not installed}'." >&2
  exit 1
fi
echo "Installed dx $installed with cargo install."

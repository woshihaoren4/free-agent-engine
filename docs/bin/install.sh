#!/usr/bin/env bash
set -euo pipefail

die() {
  echo "fae install: $*" >&2
  exit 1
}

os="$(uname -s)"
arch="$(uname -m)"
case "${os}:${arch}" in
  Darwin:arm64|Darwin:aarch64) platform="aarch64-apple-darwin" ;;
  Darwin:x86_64) platform="x86_64-apple-darwin" ;;
  Linux:x86_64|Linux:amd64) platform="x86_64-unknown-linux-gnu" ;;
  Linux:aarch64|Linux:arm64) platform="aarch64-unknown-linux-gnu" ;;
  MINGW*:x86_64|MSYS*:x86_64|CYGWIN*:x86_64)
    native_arch="${PROCESSOR_ARCHITEW6432:-${PROCESSOR_ARCHITECTURE:-AMD64}}"
    [[ "${native_arch}" == "AMD64" ]] ||
      die "unsupported system/architecture: Windows/${native_arch}; supported: Windows x64"
    platform="x86_64-pc-windows-msvc"
    ;;
  *)
    die "unsupported system/architecture: ${os}/${arch}; supported: Linux x86_64/ARM64, macOS Intel/Apple Silicon, Windows x64"
    ;;
esac

download() {
  local url="$1" output="$2"
  if command -v curl >/dev/null 2>&1; then
    if [[ "${url}" == https://* ]]; then
      curl --proto '=https' --tlsv1.2 -fsSL "${url}" -o "${output}"
    else
      curl -fsSL "${url}" -o "${output}"
    fi
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "${output}" "${url}"
  else
    die "curl or wget is required"
  fi
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{ print $1 }'
  else
    die "sha256sum or shasum is required to verify the download"
  fi
}

expand_home() {
  case "$1" in
    "~") printf '%s\n' "${HOME}" ;;
    "~/"*) printf '%s/%s\n' "${HOME}" "${1#\~/}" ;;
    *) printf '%s\n' "$1" ;;
  esac
}

version="${FAE_VERSION:-latest}"
repository="${FAE_RELEASE_REPOSITORY:-woshihaoren4/free-agent-engine}"
if [[ "${version}" == "latest" ]]; then
  release_url="https://github.com/${repository}/releases/latest/download"
else
  [[ "${version}" == v* ]] || version="v${version}"
  release_url="https://github.com/${repository}/releases/download/${version}"
fi
base_url="${FAE_INSTALL_BASE_URL:-${release_url}}"
archive_name="fae-${platform}.zip"
bin_name="fae"
default_install_dir="/usr/local/bin"
if [[ "${platform}" == *-windows-msvc ]]; then
  bin_name="fae.exe"
  default_install_dir="${HOME}/.local/bin"
fi
install_dir="$(expand_home "${FAE_INSTALL_DIR:-${default_install_dir}}")"
fae_host="$(expand_home "${FAE_HOST:-${HOME}/.fae}")"
skills_dir="$(expand_home "${FAE_SKILLS_DIR:-${fae_host}/skills}")"
agents_dir="${fae_host}/agents"
command -v unzip >/dev/null 2>&1 || die "unzip is required to extract the release package"

tmp_dir="$(mktemp -d)"
trap 'rm -rf "${tmp_dir}"' EXIT
archive="${tmp_dir}/${archive_name}"
checksum="${archive}.sha256"
if [[ -n "${FAE_INSTALL_PACKAGE_DIR:-}" ]]; then
  cp "${FAE_INSTALL_PACKAGE_DIR}/${archive_name}" "${archive}" ||
    die "release package not found: ${FAE_INSTALL_PACKAGE_DIR}/${archive_name}"
  cp "${FAE_INSTALL_PACKAGE_DIR}/${archive_name}.sha256" "${checksum}" ||
    die "checksum file not found for ${archive_name}"
else
  echo "Downloading ${base_url%/}/${archive_name}"
  download "${base_url%/}/${archive_name}" "${archive}" ||
    die "release package unavailable for ${os}/${arch} (${version}): ${archive_name}"
  download "${base_url%/}/${archive_name}.sha256" "${checksum}" ||
    die "checksum file unavailable for ${archive_name}"
fi

expected_hash="$(awk 'NF { print $1; exit }' "${checksum}")"
[[ "${expected_hash}" =~ ^[[:xdigit:]]{64}$ ]] ||
  die "invalid checksum received for ${archive_name}"
expected_hash="$(printf '%s' "${expected_hash}" | tr '[:upper:]' '[:lower:]')"
actual_hash="$(sha256 "${archive}")"
[[ "${actual_hash}" == "${expected_hash}" ]] ||
  die "checksum verification failed for ${archive_name}"
package_dir="${tmp_dir}/package"
unzip -q "${archive}" -d "${package_dir}" || die "failed to extract ${archive_name}"
[[ -s "${package_dir}/${bin_name}" ]] || die "release package does not contain ${bin_name}"
[[ -s "${package_dir}/agents/fae_prompt.txt" ]] || die "release package does not contain the default agent prompt"
for skill in fae-agent fae-workflow weather drawio-skill; do
  [[ -s "${package_dir}/skills/${skill}/SKILL.md" ]] ||
    die "release package does not contain skill ${skill}"
done

target="${install_dir}/${bin_name}"
if [[ -d "${install_dir}" && -w "${install_dir}" ]]; then
  install -m 755 "${package_dir}/${bin_name}" "${target}"
elif mkdir -p "${install_dir}" 2>/dev/null && [[ -w "${install_dir}" ]]; then
  install -m 755 "${package_dir}/${bin_name}" "${target}"
elif command -v sudo >/dev/null 2>&1; then
  echo "Installing ${bin_name} to ${install_dir} requires administrator privileges."
  sudo mkdir -p "${install_dir}"
  sudo install -m 755 "${package_dir}/${bin_name}" "${target}"
else
  die "cannot write ${install_dir}; set FAE_INSTALL_DIR to a writable directory or install sudo"
fi

mkdir -p "${skills_dir}" "${agents_dir}"
cp -R "${package_dir}/skills/." "${skills_dir}/"
agent_prompt_target="${agents_dir}/fae_prompt.txt"
if [[ -e "${agent_prompt_target}" ]]; then
  echo "Preserved existing agent prompt at ${agent_prompt_target}"
else
  install -m 644 "${package_dir}/agents/fae_prompt.txt" "${agent_prompt_target}"
fi
echo "Installed ${bin_name} to ${target} (checksum verified)"
echo "Installed bundled skills to ${skills_dir}"
case ":${PATH}:" in
  *":${install_dir}:"*) ;;
  *) echo "Add ${install_dir} to PATH before running fae." ;;
esac
echo "Set OPENAI_API_KEY, then run: fae init && fae"

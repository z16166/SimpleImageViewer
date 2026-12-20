#!/usr/bin/env bash
# Install libomp plus Mono/NuGet so vcpkg can use the GitHub Packages binary cache on macOS.
set -euo pipefail

# Keep formulae already present on the runner. Intel Homebrew has no bottles, so
# upgrading cmake or other preinstalled packages rebuilds them from source.
export HOMEBREW_NO_INSTALL_UPGRADE=1

# LibRaw openmp: Apple Clang needs Homebrew libomp at configure time.
brew install libomp

# Official Mono 6.12.0.206 universal pkg. Intel Homebrew has no bottles, so
# `brew install mono` rebuilds python@3.15, llvm, and mono from source for hours,
# and python@3.15 cannot link over the runner image's /usr/local/bin/idle3.15.
MONO_MACOS_VERSION="6.12.0.206"
MONO_MACOS_ARCHIVE_DIR="6.12.0"
MONO_MACOS_PKG_NAME="MonoFramework-MDK-${MONO_MACOS_VERSION}.macos10.xamarin.universal.pkg"
MONO_MACOS_PKG_URL="https://download.mono-project.com/archive/${MONO_MACOS_ARCHIVE_DIR}/macos-10-universal/${MONO_MACOS_PKG_NAME}"
MONO_MACOS_PKG_SHA256="80b0dbfa59ba9ed76dbf1393998e6a2ed2d1ccc8f5850c7a46fbe31a2aea88d8"
MONO_MACOS_COMMANDS="/Library/Frameworks/Mono.framework/Versions/Current/Commands"
NUGET_EXE_URL="https://dist.nuget.org/win-x86-commandline/v7.3.1/nuget.exe"

install_mono_from_official_pkg() {
  local pkg_path="${RUNNER_TEMP:-/tmp}/${MONO_MACOS_PKG_NAME}"
  curl -fsSL -o "${pkg_path}" "${MONO_MACOS_PKG_URL}"
  echo "${MONO_MACOS_PKG_SHA256}  ${pkg_path}" | shasum -a 256 -c -
  sudo installer -pkg "${pkg_path}" -target /
  export PATH="${MONO_MACOS_COMMANDS}:${PATH}"
}

if [[ "$(uname -m)" == "x86_64" ]]; then
  install_mono_from_official_pkg
else
  # vcpkg GPR binary caching runs NuGet.exe under Mono on macOS (same pattern as AlmaLinux CI).
  brew install mono
fi

mono --version

workspace="${GITHUB_WORKSPACE:?GITHUB_WORKSPACE is required}"
nuget_token="${NUGET_API_KEY:?NUGET_API_KEY is required}"
nuget_source="${NUGET_SOURCE:?NUGET_SOURCE is required}"

mkdir -p "${workspace}/.nuget-tools"
nuget_exe="${workspace}/.nuget-tools/nuget.exe"
if [[ ! -f "${nuget_exe}" ]]; then
  curl -fsSL -o "${nuget_exe}" "${NUGET_EXE_URL}"
fi
mono "${nuget_exe}" setApiKey "${nuget_token}" -Source "${nuget_source}" || true

#!/usr/bin/env bash
set -euo pipefail

# x-disk one-click installer.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.sh | bash
# Optional env vars:
#   X_DISK_VERSION          Pin a specific release tag (e.g. v0.1.0); defaults to latest release
#   X_DISK_BIN_DIR          Wrapper install directory (default: $HOME/.local/bin)
#   X_DISK_HOME             Versioned releases directory (default: $HOME/.local/share/x-disk)
#   X_DISK_AUTO_UPDATE      Enable auto-update check in wrapper (1=on, 0=off; default: 1)
#   X_DISK_UPDATE_INTERVAL  Minimum seconds between checks (default: 86400)
#   X_DISK_REPO             GitHub repo slug (default: all3n/x-disk)
#   X_DISK_RELEASE_API      Override latest release metadata URL
#   X_DISK_DOWNLOAD_BASE    Override release download base URL

X_DISK_REPO="${X_DISK_REPO:-all3n/x-disk}"
X_DISK_RELEASE_API="${X_DISK_RELEASE_API:-https://api.github.com/repos/${X_DISK_REPO}/releases/latest}"
X_DISK_DOWNLOAD_BASE="${X_DISK_DOWNLOAD_BASE:-https://github.com/${X_DISK_REPO}/releases/download}"
X_DISK_BIN_DIR="${X_DISK_BIN_DIR:-${HOME}/.local/bin}"
X_DISK_HOME="${X_DISK_HOME:-${HOME}/.local/share/x-disk}"

log() {
  printf '[x-disk-install] %s\n' "$*" >&2
}

die() {
  printf '[x-disk-install] error: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"
}

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}" in
    Darwin) os="darwin" ;;
    Linux)  os="linux" ;;
    *)      die "unsupported OS: ${os} (supported: Darwin, Linux)" ;;
  esac
  case "${arch}" in
    arm64|aarch64) arch="aarch64" ;;
    x86_64|amd64)  arch="x86_64" ;;
    *)             die "unsupported architecture: ${arch}" ;;
  esac
  if [ "${os}" = "darwin" ] && [ "${arch}" = "aarch64" ]; then
    arch="arm64"
  fi
  printf '%s-%s\n' "${os}" "${arch}"
}

sha256_file() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${file}" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${file}" | awk '{print tolower($1)}'
  else
    die "neither sha256sum nor shasum is available for checksum verification"
  fi
}

fetch_latest_tag() {
  local json tag
  json="$(curl -fsSL --connect-timeout 5 --max-time 15 -H 'Accept: application/vnd.github+json' "${X_DISK_RELEASE_API}")" \
    || die "failed to query latest release from ${X_DISK_RELEASE_API}"
  tag="$(printf '%s' "${json}" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  [ -n "${tag}" ] || die "could not parse tag_name from ${X_DISK_RELEASE_API}"
  printf '%s\n' "${tag}"
}

install_release() {
  local tag="$1"
  local target="$2"
  local asset="x-disk-${tag}-${target}.tar.gz"
  local base_url="${X_DISK_DOWNLOAD_BASE}/${tag}"
  local tmpdir archive sums expected actual stage_dir release_dir extracted_bin

  tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/x-disk-install.XXXXXX")"
  trap 'rm -rf "${tmpdir:-}"' RETURN

  archive="${tmpdir}/${asset}"
  sums="${tmpdir}/SHA256SUMS.txt"

  log "downloading ${asset} (${tag})..."
  curl -fsSL --connect-timeout 10 --max-time 300 -o "${archive}" "${base_url}/${asset}" \
    || die "failed to download ${base_url}/${asset}"
  curl -fsSL --connect-timeout 10 --max-time 30 -o "${sums}" "${base_url}/SHA256SUMS.txt" \
    || die "failed to download ${base_url}/SHA256SUMS.txt"

  expected="$(awk -v asset="${asset}" '
    {
      name = $2
      sub(/^\*/, "", name)
      sub(/^\.\//, "", name)
      if (name == asset) { print tolower($1); exit }
    }
  ' "${sums}")"
  [ -n "${expected}" ] || die "checksum entry for ${asset} not found in SHA256SUMS.txt"

  actual="$(sha256_file "${archive}")"
  [ "${actual}" = "${expected}" ] || die "SHA-256 mismatch for ${asset}: expected ${expected}, got ${actual}"

  stage_dir="${tmpdir}/extract"
  mkdir -p "${stage_dir}"
  tar -xzf "${archive}" -C "${stage_dir}"

  extracted_bin="${stage_dir}/x-disk-${tag}-${target}/x-disk"
  if [ ! -f "${extracted_bin}" ]; then
    extracted_bin="$(find "${stage_dir}" -maxdepth 3 -type f -name 'x-disk' | head -n 1)"
  fi
  [ -n "${extracted_bin}" ] && [ -f "${extracted_bin}" ] || die "x-disk binary missing in archive ${asset}"

  mkdir -p "${X_DISK_HOME}/releases"
  release_dir="${X_DISK_HOME}/releases/${tag}"
  rm -rf "${release_dir}.tmp.$$" "${release_dir}"
  mv "$(dirname "${extracted_bin}")" "${release_dir}.tmp.$$"
  chmod +x "${release_dir}.tmp.$$/x-disk"
  mv "${release_dir}.tmp.$$" "${release_dir}"

  ln -sfn "releases/${tag}" "${X_DISK_HOME}/current"
  printf '%s\n' "${tag}" > "${X_DISK_HOME}/version"
  date +%s > "${X_DISK_HOME}/last_check"
}

write_wrapper() {
  local wrapper_path="${X_DISK_BIN_DIR}/x-disk"
  local tmp_wrapper="${wrapper_path}.tmp.$$"
  mkdir -p "${X_DISK_BIN_DIR}"
  cat <<'EOF' > "${tmp_wrapper}"
#!/usr/bin/env bash
set -euo pipefail

# x-disk self-updating CLI wrapper installed by scripts/install.sh.
X_DISK_REPO="${X_DISK_REPO:-all3n/x-disk}"
X_DISK_RELEASE_API="${X_DISK_RELEASE_API:-https://api.github.com/repos/${X_DISK_REPO}/releases/latest}"
X_DISK_DOWNLOAD_BASE="${X_DISK_DOWNLOAD_BASE:-https://github.com/${X_DISK_REPO}/releases/download}"
X_DISK_HOME="${X_DISK_HOME:-${HOME}/.local/share/x-disk}"
X_DISK_AUTO_UPDATE="${X_DISK_AUTO_UPDATE:-1}"
X_DISK_UPDATE_INTERVAL="${X_DISK_UPDATE_INTERVAL:-86400}"

xd_log() {
  printf '[x-disk] %s\n' "$*" >&2
}

xd_detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}" in
    Darwin) os="darwin" ;;
    Linux)  os="linux" ;;
    *)      return 1 ;;
  esac
  case "${arch}" in
    arm64|aarch64) arch="aarch64" ;;
    x86_64|amd64)  arch="x86_64" ;;
    *)             return 1 ;;
  esac
  if [ "${os}" = "darwin" ] && [ "${arch}" = "aarch64" ]; then
    arch="arm64"
  fi
  printf '%s-%s\n' "${os}" "${arch}"
}

xd_sha256_file() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${file}" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${file}" | awk '{print tolower($1)}'
  else
    return 1
  fi
}

xd_current_version() {
  if [ -f "${X_DISK_HOME}/version" ]; then
    tr -d '[:space:]' < "${X_DISK_HOME}/version"
  else
    printf ''
  fi
}

# Returns 0 when candidate tag is strictly newer than current tag (handles vX.Y.Z; falls back to !=).
xd_should_update() {
  local current="$1"
  local candidate="$2"
  [ -n "${candidate}" ] || return 1
  [ "${candidate}" != "${current}" ] || return 1
  if [ -z "${current}" ]; then
    return 0
  fi
  local c_clean l_clean c_pre l_pre
  c_clean="${current#v}"
  l_clean="${candidate#v}"
  c_pre=""
  l_pre=""
  case "${c_clean}" in *-*) c_pre="${c_clean#*-}"; c_clean="${c_clean%%-*}" ;; esac
  case "${l_clean}" in *-*) l_pre="${l_clean#*-}"; l_clean="${l_clean%%-*}" ;; esac
  if printf '%s.%s' "${c_clean}" "${l_clean}" | grep -Eq '^[0-9]+(\.[0-9]+){2}\.[0-9]+(\.[0-9]+){2}$'; then
    local c1 c2 c3 l1 l2 l3
    IFS=. read -r c1 c2 c3 <<VER
${c_clean}
VER
    IFS=. read -r l1 l2 l3 <<VER
${l_clean}
VER
    if [ "${l1}" -gt "${c1}" ] 2>/dev/null; then return 0; fi
    if [ "${l1}" -lt "${c1}" ] 2>/dev/null; then return 1; fi
    if [ "${l2}" -gt "${c2}" ] 2>/dev/null; then return 0; fi
    if [ "${l2}" -lt "${c2}" ] 2>/dev/null; then return 1; fi
    if [ "${l3}" -gt "${c3}" ] 2>/dev/null; then return 0; fi
    if [ "${l3}" -lt "${c3}" ] 2>/dev/null; then return 1; fi
    # Equal base X.Y.Z: stable release supersedes a pre-release of the same X.Y.Z.
    [ -n "${c_pre}" ] && [ -z "${l_pre}" ] && return 0
    return 1
  fi
  return 0
}

xd_fetch_latest_tag() {
  local connect_timeout="$1"
  local max_time="$2"
  local json tag
  json="$(curl -fsSL --connect-timeout "${connect_timeout}" --max-time "${max_time}" \
    -H 'Accept: application/vnd.github+json' "${X_DISK_RELEASE_API}")" || return 1
  tag="$(printf '%s' "${json}" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  [ -n "${tag}" ] || return 1
  printf '%s\n' "${tag}"
}

xd_prune_old_releases() {
  local current_tag="$1"
  local releases_dir="${X_DISK_HOME}/releases"
  [ -d "${releases_dir}" ] || return 0
  # Keep current plus at most 1 previously installed version.
  local keep_prev=""
  local entry base
  for entry in $(ls -1t "${releases_dir}" 2>/dev/null || true); do
    base="$(basename "${entry}")"
    [ "${base}" = "${current_tag}" ] && continue
    case "${base}" in
      *.tmp.*) continue ;;
    esac
    if [ -z "${keep_prev}" ]; then
      keep_prev="${base}"
    else
      rm -rf "${releases_dir}/${base}" || true
    fi
  done
}

xd_install_tag() {
  local tag="$1"
  local connect_timeout="$2"
  local max_time="$3"
  local target asset base_url tmpdir archive sums expected actual stage_dir release_dir extracted_bin

  target="$(xd_detect_target)" || return 1
  asset="x-disk-${tag}-${target}.tar.gz"
  base_url="${X_DISK_DOWNLOAD_BASE}/${tag}"
  tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/x-disk-update.XXXXXX")" || return 1

  archive="${tmpdir}/${asset}"
  sums="${tmpdir}/SHA256SUMS.txt"

  if ! curl -fsSL --connect-timeout "${connect_timeout}" --max-time "${max_time}" -o "${archive}" "${base_url}/${asset}"; then
    rm -rf "${tmpdir}"
    return 1
  fi
  if ! curl -fsSL --connect-timeout "${connect_timeout}" --max-time 20 -o "${sums}" "${base_url}/SHA256SUMS.txt"; then
    rm -rf "${tmpdir}"
    return 1
  fi

  expected="$(awk -v asset="${asset}" '
    {
      name = $2
      sub(/^\*/, "", name)
      sub(/^\.\//, "", name)
      if (name == asset) { print tolower($1); exit }
    }
  ' "${sums}")"
  if [ -z "${expected}" ]; then
    rm -rf "${tmpdir}"
    return 1
  fi

  actual="$(xd_sha256_file "${archive}")" || {
    rm -rf "${tmpdir}"
    return 1
  }
  if [ "${actual}" != "${expected}" ]; then
    xd_log "update aborted: SHA-256 mismatch for ${asset}"
    rm -rf "${tmpdir}"
    return 1
  fi

  stage_dir="${tmpdir}/extract"
  mkdir -p "${stage_dir}"
  if ! tar -xzf "${archive}" -C "${stage_dir}"; then
    rm -rf "${tmpdir}"
    return 1
  fi

  extracted_bin="${stage_dir}/x-disk-${tag}-${target}/x-disk"
  if [ ! -f "${extracted_bin}" ]; then
    extracted_bin="$(find "${stage_dir}" -maxdepth 3 -type f -name 'x-disk' | head -n 1)"
  fi
  if [ -z "${extracted_bin}" ] || [ ! -f "${extracted_bin}" ]; then
    rm -rf "${tmpdir}"
    return 1
  fi

  mkdir -p "${X_DISK_HOME}/releases"
  release_dir="${X_DISK_HOME}/releases/${tag}"
  rm -rf "${release_dir}.tmp.$$" "${release_dir}"
  mv "$(dirname "${extracted_bin}")" "${release_dir}.tmp.$$"
  chmod +x "${release_dir}.tmp.$$/x-disk"
  mv "${release_dir}.tmp.$$" "${release_dir}"
  ln -sfn "releases/${tag}" "${X_DISK_HOME}/current"
  printf '%s\n' "${tag}" > "${X_DISK_HOME}/version"
  rm -rf "${tmpdir}"
  xd_prune_old_releases "${tag}"
}

xd_acquire_lock() {
  local lock_dir="${X_DISK_HOME}/update.lock"
  mkdir -p "${X_DISK_HOME}"
  if mkdir "${lock_dir}" 2>/dev/null; then
    return 0
  fi
  # Reap stale lock older than 10 minutes in case a prior updater crashed.
  if [ -n "$(find "${lock_dir}" -maxdepth 0 -mmin +10 2>/dev/null || true)" ]; then
    rmdir "${lock_dir}" 2>/dev/null || true
    mkdir "${lock_dir}" 2>/dev/null && return 0
  fi
  return 1
}

xd_release_lock() {
  rmdir "${X_DISK_HOME}/update.lock" 2>/dev/null || true
}

xd_auto_update() {
  local bin_missing="$1"
  local now last_check current latest

  if [ "${bin_missing}" != "1" ]; then
    [ "${X_DISK_AUTO_UPDATE}" != "0" ] || return 0
    now="$(date +%s)"
    last_check=0
    if [ -f "${X_DISK_HOME}/last_check" ]; then
      last_check="$(tr -d '[:space:]' < "${X_DISK_HOME}/last_check" 2>/dev/null || printf '0')"
      case "${last_check}" in
        *[!0-9]*|"") last_check=0 ;;
      esac
    fi
    if [ $((now - last_check)) -lt "${X_DISK_UPDATE_INTERVAL}" ]; then
      return 0
    fi
  fi

  xd_acquire_lock || return 0
  # Record timestamp before network call when checking periodically so offline runs do not stall every command.
  date +%s > "${X_DISK_HOME}/last_check" 2>/dev/null || true

  current="$(xd_current_version)"
  if latest="$(xd_fetch_latest_tag 2 4)"; then
    if [ "${bin_missing}" = "1" ] || xd_should_update "${current}" "${latest}"; then
      if xd_install_tag "${latest}" 5 300; then
        if [ -n "${current}" ]; then
          xd_log "updated ${current} -> ${latest}"
        else
          xd_log "installed ${latest}"
        fi
      fi
    fi
  fi
  xd_release_lock
}

xd_cmd_upgrade() {
  local check_only=0
  local target_tag=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --check)
        check_only=1
        shift
        ;;
      --version)
        shift
        [ "$#" -gt 0 ] || { xd_log "missing argument for --version"; return 1; }
        target_tag="$1"
        shift
        ;;
      --version=*)
        target_tag="${1#*=}"
        shift
        ;;
      -h|--help)
        cat >&2 <<USAGE
Usage: x-disk upgrade [--check] [--version <TAG>]

Options:
  --check            Check whether a newer release is available without installing
  --version <TAG>    Install an explicit release tag (e.g. v0.1.0)
USAGE
        return 0
        ;;
      *)
        xd_log "unknown option for upgrade: $1"
        return 1
        ;;
    esac
  done

  local current
  current="$(xd_current_version)"
  if [ -z "${target_tag}" ]; then
    target_tag="$(xd_fetch_latest_tag 5 15)" || {
      xd_log "failed to query latest release from ${X_DISK_RELEASE_API}"
      return 1
    }
  fi

  if [ "${check_only}" = "1" ]; then
    if xd_should_update "${current}" "${target_tag}"; then
      xd_log "update available: ${current:-none} -> ${target_tag}"
    else
      xd_log "already up to date (${current:-${target_tag}})"
    fi
    return 0
  fi

  if [ "${current}" = "${target_tag}" ] && [ -x "${X_DISK_HOME}/current/x-disk" ]; then
    xd_log "already on ${target_tag}"
    date +%s > "${X_DISK_HOME}/last_check" 2>/dev/null || true
    return 0
  fi

  xd_acquire_lock || { xd_log "another update is already in progress"; return 1; }
  trap 'xd_release_lock' EXIT INT TERM
  if xd_install_tag "${target_tag}" 10 300; then
    date +%s > "${X_DISK_HOME}/last_check" 2>/dev/null || true
    xd_log "installed ${target_tag}"
  else
    xd_log "failed to install ${target_tag}"
    return 1
  fi
}

xd_cmd_uninstall() {
  local self
  self="$0"
  rm -rf "${X_DISK_HOME}"
  rm -f "${self}"
  xd_log "removed x-disk wrapper and releases (${X_DISK_HOME})"
}

case "${1:-}" in
  upgrade|self-update)
    shift
    xd_cmd_upgrade "$@"
    exit $?
    ;;
  self-uninstall)
    xd_cmd_uninstall
    exit $?
    ;;
esac

real_bin="${X_DISK_HOME}/current/x-disk"
if [ ! -x "${real_bin}" ]; then
  xd_auto_update 1 || true
else
  case "${1:-}" in
    --version|-V|--help|-h|help) ;;
    *) xd_auto_update 0 || true ;;
  esac
fi

[ -x "${real_bin}" ] || {
  xd_log "no installed x-disk binary at ${real_bin}; run scripts/install.sh or x-disk upgrade"
  exit 1
}

if [ -z "${X_DISK_WEB_DIR:-}" ] && [ -f "${X_DISK_HOME}/current/web/index.html" ]; then
  export X_DISK_WEB_DIR="${X_DISK_HOME}/current/web"
fi

exec "${real_bin}" "$@"
EOF
  chmod 0755 "${tmp_wrapper}"
  mv -f "${tmp_wrapper}" "${wrapper_path}"
}

main() {
  need_cmd curl
  need_cmd tar
  need_cmd awk
  need_cmd sed

  local target tag
  target="$(detect_target)"
  tag="${X_DISK_VERSION:-}"
  if [ -z "${tag}" ]; then
    tag="$(fetch_latest_tag)"
  fi

  install_release "${tag}" "${target}"
  write_wrapper

  log "installed x-disk ${tag} (${target})"
  log "wrapper: ${X_DISK_BIN_DIR}/x-disk"
  log "home:    ${X_DISK_HOME}/current"
  case ":${PATH}:" in
    *":${X_DISK_BIN_DIR}:"*) ;;
    *)
      log "note: add '${X_DISK_BIN_DIR}' to your PATH, e.g.:"
      log "  export PATH=\"${X_DISK_BIN_DIR}:\$PATH\""
      ;;
  esac
}

main "$@"

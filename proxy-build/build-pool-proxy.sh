#!/usr/bin/env bash
# Build-Pool-Proxy.ps1 on Linux: tests and builds the pool's proxy (CLIProxyAPI 5b27856 with
# pool.patch) into a candidate executable.
#
# Usage: build-pool-proxy.sh <version> [root] [output]
#   version  7.2.158-pool.<n>, as the Windows script takes it
#   root     the install (default: $AGENT_POOLS_ROOT, else ~/AgentPools); it holds
#            proxy-upstream-5b27856.tar.gz
#   output   the candidate (default: <root>/build/candidate)
#
# The source is upstream extracted into a new temporary directory with pool.patch applied, as
# New-Proxy-Source.ps1 -Target makes it, unless SOURCE names a directory to build instead. Go is
# the one on PATH (Ubuntu's golang-go), GOTOOLCHAIN=local, with the module and build caches under
# <root>/build. The test gates are Build-Pool-Proxy.ps1's: keep the two lists in step.
set -euo pipefail

version=${1:-}
if [[ ! $version =~ ^7\.2\.158-pool\.[0-9]+$ ]]; then
  echo "usage: $0 7.2.158-pool.<n> [root] [output]" >&2
  exit 2
fi
root=$(realpath "${2:-${AGENT_POOLS_ROOT:-$HOME/AgentPools}}")
output=$(realpath -m "${3:-$root/build/candidate}")
here=$(cd "$(dirname "$0")" && pwd)
tarball=$root/proxy-upstream-5b27856.tar.gz

export GOTOOLCHAIN=local
export GOMODCACHE=$root/build/modcache
export GOCACHE=$root/build/buildcache
export CGO_ENABLED=1

temp=
cleanup() { [[ -n $temp ]] && rm -rf -- "$temp"; return 0; }
trap cleanup EXIT

if [[ -n ${SOURCE:-} ]]; then
  source_dir=$(realpath "$SOURCE")
else
  [[ -f $tarball ]] || { echo "$tarball is missing" >&2; exit 1; }
  temp=$(mktemp -d -t pool-proxy-upstream-XXXXXXXX)
  tar -xzf "$tarball" -C "$temp"
  tops=("$temp"/*/)
  [[ ${#tops[@]} -eq 1 ]] || { echo "$tarball should hold one top-level directory" >&2; exit 1; }
  source_dir=${tops[0]%/}
  git -c core.autocrlf=false -C "$source_dir" apply --binary --whitespace=nowarn "$here/pool.patch"
fi

mkdir -p "$(dirname "$output")"
cd "$source_dir"

# Build-Pool-Proxy.ps1's first gate (the plugin-directory tests are skipped there too).
go test ./sdk/cliproxy ./sdk/cliproxy/auth ./sdk/api/handlers/... ./internal/registry ./internal/clientversion \
  ./internal/livemodels ./internal/api/handlers/management ./internal/runtime/executor/helps \
  ./internal/translator/claude/... ./internal/translator/common ./internal/auth/claude ./internal/client/codex/models \
  -skip 'ReturnsNotFoundForUnknownPlugin' -count=1 -timeout 300s

# Its executor gate: only the pool's own suites in that package.
go test ./internal/runtime/executor -run 'SearchProvenance|ForeignSearchProvenance|TranslatedResponsesHistoryRecovers|DoesNotResendOnOtherBadRequests|ResendsAtMostOnce|SingleUpstreamSendBoundary|InStreamOverload|HandshakeBuffer|BootstrapBuffering|ToolThreads|RemapOAuthToolNames|FableOnly|FableRetryDuration|SharedOrAmbiguousRejection|AuthManager_|RateLimit_|HonorsAnthropicRateLimitHeaders|RealRateLimitStaysCredentialScoped|DesktopSideQuery|MidSystem|MidDeveloperMessage|PortableClaude|PortableCompaction|PortableCodex|PortableNative|CachedClaudeSummary' -count=1 -timeout 300s

built_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
go build -ldflags "-s -w -X main.Version=$version -X main.Commit=5b278561+pool-recovery -X main.BuildDate=$built_at" -o "$output" ./cmd/server

reported=$("$output" --version 2>&1 | head -n 1 || true)
if [[ $reported != *"Version: $version,"* ]]; then
  echo "Built binary reports '$reported', expected version $version" >&2
  exit 1
fi
echo "Built $output ($reported)"

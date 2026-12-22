param(
    [string]$RemoteHost = "Vun",
    [string]$RemoteDir = "/opt/TinyRobots",
    [string]$WslDistro = "Ubuntu",
    [switch]$SkipFrontend,
    [switch]$SkipGitPull
)

$ErrorActionPreference = "Stop"
$swTotal = [System.Diagnostics.Stopwatch]::StartNew()

$repoRoot = (Resolve-Path (Split-Path -Parent $PSScriptRoot)).Path

function Convert-ToWslPath([string]$winPath) {
    $full = [System.IO.Path]::GetFullPath($winPath)
    if ($full -match '^([A-Za-z]):\\(.*)$') {
        $drive = $Matches[1].ToLowerInvariant()
        $rest = $Matches[2] -replace '\\', '/'
        return "/mnt/$drive/$rest"
    }
    throw "Unsupported Windows path for WSL conversion: $winPath"
}

function Format-BashSingleQuoted([string]$val) {
    return "'" + ($val -replace "'", "'""'""'") + "'"
}

function Convert-ToUtf8LfBase64([string]$scriptText) {
    $lf = $scriptText -replace "`r`n", "`n"
    return [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($lf))
}

$wslRepo = Convert-ToWslPath $repoRoot
$localGz = Join-Path ([System.IO.Path]::GetTempPath()) ("tinyrobots-deploy-{0}.bin.gz" -f [guid]::NewGuid().ToString("N").Substring(0, 8))
$wslGz = Convert-ToWslPath $localGz

try {
    # 1. Build Svelte 5 frontend locally
    if (-not $SkipFrontend) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Write-Host "[1/3] Building Svelte 5 frontend locally..." -ForegroundColor Cyan
        Push-Location (Join-Path $repoRoot "frontend")
        try {
            pnpm run build
            if ($LASTEXITCODE -ne 0) { throw "Frontend build failed (exit $LASTEXITCODE)" }
        } finally {
            Pop-Location
        }
        Write-Host ("      Frontend built in {0:N1}s" -f $sw.Elapsed.TotalSeconds) -ForegroundColor Green
    } else {
        Write-Host "[1/3] Skipping frontend build (-SkipFrontend)" -ForegroundColor DarkGray
    }

    if (-not (Test-Path (Join-Path $repoRoot "frontend\dist\index.html"))) {
        throw "frontend/dist/index.html is missing; run without -SkipFrontend first."
    }

    # 2. Cross-compile static x86_64-unknown-linux-musl binary inside WSL2
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Write-Host "[2/3] Compiling static Linux musl binary in WSL2 ($WslDistro)..." -ForegroundColor Cyan

    $wslBuildBody = @'
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
if ! command -v cargo >/dev/null 2>&1; then
  echo "ERROR: cargo not found in WSL ($HOME/.cargo/bin). Install rustup first." >&2
  exit 1
fi
if ! command -v musl-gcc >/dev/null 2>&1; then
  echo "ERROR: musl-gcc not found in WSL. Install musl-tools first." >&2
  exit 1
fi

export CARGO_TARGET_DIR="$HOME/.cache/tinyrobots-musl-target"
export CC_x86_64_unknown_linux_musl="musl-gcc"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="musl-gcc"
export RUSTFLAGS="-C target-feature=+crt-static"

cd "$REPO_DIR"
touch src/assets.rs
cargo build --release --locked --target x86_64-unknown-linux-musl

BIN="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/tinyrobots"
if [ ! -x "$BIN" ]; then
  echo "ERROR: built binary missing at $BIN" >&2
  exit 1
fi
if command -v file >/dev/null 2>&1; then
  file "$BIN"
fi
ls -lh "$BIN"
gzip -c -9 "$BIN" > "$OUT_GZ"
ls -lh "$OUT_GZ"
'@

    $wslFull = "REPO_DIR=$(Format-BashSingleQuoted $wslRepo)`nOUT_GZ=$(Format-BashSingleQuoted $wslGz)`n$wslBuildBody"
    (Convert-ToUtf8LfBase64 $wslFull) | wsl -d $WslDistro -- sh -c 'base64 -di | bash'
    if ($LASTEXITCODE -ne 0) { throw "WSL musl build failed (exit $LASTEXITCODE)" }
    if (-not (Test-Path $localGz)) { throw "Compressed binary not found at $localGz" }
    Write-Host ("      Rust musl binary built & compressed in {0:N1}s" -f $sw.Elapsed.TotalSeconds) -ForegroundColor Green

    # 3. Upload compressed binary & rebuild minimal Alpine runtime image on remote host
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $remoteGz = "/tmp/tinyrobots-deploy-$([guid]::NewGuid().ToString('N').Substring(0, 8)).bin.gz"
    Write-Host "[3/3] Uploading binary to $RemoteHost and restarting container..." -ForegroundColor Cyan

    scp -q -o ConnectTimeout=10 $localGz "${RemoteHost}:${remoteGz}"
    if ($LASTEXITCODE -ne 0) { throw "scp upload to $RemoteHost failed (exit $LASTEXITCODE)" }

    $skipGitFlag = if ($SkipGitPull) { "1" } else { "0" }
    $remoteBody = @'
set -euo pipefail
STAGE="$(mktemp -d /tmp/tinyrobots-prebuilt.XXXXXX)"
cleanup() {
  rm -rf "$STAGE" "$REMOTE_GZ"
}
trap cleanup EXIT

cd "$REMOTE_DIR"
if [ "$SKIP_GIT" != "1" ]; then
  git fetch origin main
  git pull --ff-only origin main
fi

gzip -dc "$REMOTE_GZ" > "$STAGE/tinyrobots"
chmod 0755 "$STAGE/tinyrobots"
cp "$REMOTE_DIR/Dockerfile.prebuilt" "$STAGE/Dockerfile.prebuilt"
cp "$REMOTE_DIR/config.example.yaml" "$STAGE/config.example.yaml"

docker build -q -f "$STAGE/Dockerfile.prebuilt" -t tinyrobots-rs:latest "$STAGE" >/dev/null
docker compose up -d --no-build
sleep 3

docker ps --format "table {{.Names}}\t{{.Image}}\t{{.Status}}"
docker stats --no-stream --format "table {{.Name}}\t{{.MemUsage}}\t{{.PIDs}}" tinyrobots
docker images --format "table {{.Repository}}:{{.Tag}}\t{{.Size}}" tinyrobots-rs:latest
docker logs --tail 8 tinyrobots
docker image prune -f >/dev/null 2>&1 || true
'@

    $remoteFull = "REMOTE_DIR=$(Format-BashSingleQuoted $RemoteDir)`nREMOTE_GZ=$(Format-BashSingleQuoted $remoteGz)`nSKIP_GIT=$(Format-BashSingleQuoted $skipGitFlag)`n$remoteBody"
    (Convert-ToUtf8LfBase64 $remoteFull) | ssh -o ConnectTimeout=10 $RemoteHost "base64 -di | bash"
    if ($LASTEXITCODE -ne 0) { throw "Remote deploy on $RemoteHost failed (exit $LASTEXITCODE)" }

    Write-Host ("      Upload + restart finished in {0:N1}s" -f $sw.Elapsed.TotalSeconds) -ForegroundColor Green
    Write-Host ("DONE! Total deploy time: {0:N1}s" -f $swTotal.Elapsed.TotalSeconds) -ForegroundColor Green
} finally {
    if (Test-Path $localGz) {
        Remove-Item -Force $localGz -ErrorAction SilentlyContinue
    }
}

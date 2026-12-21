<#
.SYNOPSIS
    Universal Quality Gate for opc-cli.
.DESCRIPTION
    Runs cargo fmt, clippy, doc tests, and standard workspace tests.
    Halts execution strictly on any non-zero exit code.
    Reports What/Where/Why on failure for human and AI diagnostics.
.PARAMETER Verbose
    When set, captures cargo output and replays the last 20 lines on failure.
#>

param(
    [switch]$Verbose
)

$ErrorActionPreference = 'Stop'
$ErrorView = 'NormalView'

# Temp log for -Verbose stderr capture
$script:LogFile = [System.IO.Path]::GetTempFileName()

function Invoke-Gate {
    param(
        [string]$GateName,
        [string]$Command
    )

    Write-Host "`n>>> $GateName" -ForegroundColor Yellow

    if ($Verbose) {
        Invoke-Expression "$Command 2>&1" | Tee-Object -FilePath $script:LogFile
    } else {
        Invoke-Expression $Command
    }

    if ($LASTEXITCODE -ne 0) {
        Write-Host "`n========================================" -ForegroundColor Red
        Write-Host " VERIFICATION FAILED" -ForegroundColor Red
        Write-Host "========================================" -ForegroundColor Red
        Write-Host " What : $GateName" -ForegroundColor Red
        Write-Host " Where: $Command" -ForegroundColor Red
        Write-Host " Why  : Process exited with code $LASTEXITCODE" -ForegroundColor Red

        if ($Verbose -and (Test-Path $script:LogFile)) {
            Write-Host " Hint : Last 20 lines of output:" -ForegroundColor Red
            Get-Content $script:LogFile -Tail 20 | ForEach-Object {
                Write-Host "   $_" -ForegroundColor DarkRed
            }
        }

        Write-Host "========================================`n" -ForegroundColor Red
        exit $LASTEXITCODE
    }
}

Write-Host "Running Verification Pipeline..." -ForegroundColor Cyan

Invoke-Gate -GateName "Formatter Check" -Command "cargo fmt --all -- --check"
Invoke-Gate -GateName "Linter Check" -Command "cargo clippy --workspace --all-targets --all-features -- -D warnings"
Invoke-Gate -GateName "Doc Compilation Check" -Command "cargo test --doc --workspace"
Invoke-Gate -GateName "Unit & Integration Tests" -Command "cargo test --workspace"

# Polyfill Compilation Gate — compat/ crates excluded from workspace,
# so they must be compiled independently to catch breakage.
$compatDir = Join-Path $PSScriptRoot ".." "compat"
if (Test-Path $compatDir) {
    $polyfillManifests = @(Get-ChildItem -Path $compatDir -Filter "Cargo.toml" -Recurse -Depth 1)
    foreach ($manifest in $polyfillManifests) {
        $crateName = (Split-Path -Parent $manifest.FullName | Split-Path -Leaf)
        Invoke-Gate -GateName "Polyfill Build: $crateName" -Command "cargo build --manifest-path `"$($manifest.FullName)`" --release"
    }
}

# End-to-End Gate — opc-da-client-test 对自建 server 跑 32 探针（三阶段，Windows COM job）。
# 释放旧 server exe → 重 build（库 bin + sim 两个 exe）→ 各自 /RegServer（双视图注册）
# → 跑 client-test（exit 0 = 32 passed）→ 清理。
# 两个 exe 都要注册：阶段 1/2 用 opc-da-server.exe，阶段 3 用 opc-da-server-sim.exe；后者
# ProgID 未注册时 client 的 CLSIDFromProgID 直接失败。
# 注意：/RegServer 需管理员，且会把两个 ProgID 的 LocalServer32 改写为 target\debug 下本仓库
# 的 exe（覆盖机器上原有安装）。
$serverExe = Join-Path $PSScriptRoot ".." "target" "debug" "opc-da-server.exe"
$simExe = Join-Path $PSScriptRoot ".." "target" "debug" "opc-da-server-sim.exe"
taskkill /F /IM opc-da-server.exe 2>$null | Out-Null
taskkill /F /IM opc-da-server-sim.exe 2>$null | Out-Null
Invoke-Gate -GateName "End-to-End Server Build" -Command "cargo build -p opc-da-server -p opc-da-server-sim"

# ProgID 已注册时可跳过 /RegServer：注册写 HKCR，需管理员；非提权开发机上重复注册
# 只会让门假失败（e2e 子进程自 CoRegisterClassObject，SCM 直接路由，不依赖 LocalServer32）。
# 干净机器上两项都缺失 → 仍走注册路径，缺权限时门会明确失败。
function Test-ProgIdRegistered {
    param([string]$ProgId)
    return (Test-Path "Registry::HKEY_CLASSES_ROOT\$ProgId\CLSID")
}

if ((Test-ProgIdRegistered "opc-da-rs.Server.1") -and (Test-ProgIdRegistered "opc-da-rs.Sim.1")) {
    Write-Host "`n>>> End-to-End Register: skipped (ProgIDs already registered; re-register needs admin)" -ForegroundColor Yellow
} else {
    Invoke-Gate -GateName "End-to-End Register: opc-da-server (/RegServer)" -Command "& '$serverExe' '/RegServer'"
    Invoke-Gate -GateName "End-to-End Register: opc-da-server-sim (/RegServer)" -Command "& '$simExe' '/RegServer'"
}

Invoke-Gate -GateName "End-to-End Client Test (32 probes)" -Command "cargo run -p opc-da-client-test"
# DA 2.0/3.0 接口方法覆盖矩阵：raw COM 逐一调用 75 个接口方法（含回调/枚举器）。
Invoke-Gate -GateName "DA 2.0/3.0 Interface Matrix (75 probes)" -Command "cargo run -p opc-da-client-test -- matrix"
taskkill /F /IM opc-da-server.exe 2>$null | Out-Null
taskkill /F /IM opc-da-server-sim.exe 2>$null | Out-Null

# Cleanup temp log
if (Test-Path $script:LogFile) { Remove-Item $script:LogFile -ErrorAction SilentlyContinue }

Write-Host "`nAll Gates Passed! ✅" -ForegroundColor Green
exit 0

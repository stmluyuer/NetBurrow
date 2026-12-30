# Requires Windows PowerShell 5.1 or newer. Keep this file UTF-8 with BOM.
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$ClientOnly,
    [switch]$CrossOver,
    [switch]$KeepVersion,
    [switch]$Offline,
    [ValidatePattern('^[0-9a-f]{8}$')]
    [string]$BuildTag,
    [ValidatePattern('^[a-z0-9][a-z0-9-]{0,31}$')]
    [string]$PackageLabel,
    [ValidatePattern('^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$')]
    [string]$Version,
    [ValidateNotNullOrEmpty()]
    [string]$ReleaseNotesPath,
    [ValidateNotNullOrEmpty()]
    [string]$SigningKeyPath
)

$ErrorActionPreference = 'Stop'
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false)
$PSDefaultParameterValues['*:Encoding'] = 'utf8'

if ($PSBoundParameters.ContainsKey('ReleaseNotesPath')) {
    $ReleaseNotesPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ReleaseNotesPath)
}
if ($PSBoundParameters.ContainsKey('SigningKeyPath')) {
    $SigningKeyPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($SigningKeyPath)
}
$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location -LiteralPath $repoRoot
# Use the repository toolchain only when its configured binaries are available.
# Otherwise preserve the user's normal Rust environment.
$cargo = $null
$localRustup = Join-Path $repoRoot '.local\rustup'
$localSettings = Join-Path $localRustup 'settings.toml'
if (Test-Path -LiteralPath $localSettings -PathType Leaf) {
    $settingsText = [IO.File]::ReadAllText($localSettings, [Text.Encoding]::UTF8)
    $toolchainMatch = [regex]::Match($settingsText, '(?m)^default_toolchain\s*=\s*"([^"/\\]+)"\s*$')
    if ($toolchainMatch.Success) {
        $localBin = Join-Path $localRustup ("toolchains\{0}\bin" -f $toolchainMatch.Groups[1].Value)
        $localCargo = Join-Path $localBin 'cargo.exe'
        if ((Test-Path -LiteralPath $localCargo -PathType Leaf) -and
            (Test-Path -LiteralPath (Join-Path $localBin 'rustc.exe') -PathType Leaf) -and
            (Test-Path -LiteralPath (Join-Path $localBin 'rustdoc.exe') -PathType Leaf)) {
            $cargo = $localCargo
            $env:CARGO_HOME = Join-Path $repoRoot '.local\cargo'
            $env:RUSTUP_HOME = $localRustup
            $env:RUSTC = Join-Path $localBin 'rustc.exe'
            $env:RUSTDOC = Join-Path $localBin 'rustdoc.exe'
            $env:PATH = "$localBin;$env:PATH"
        }
    }
}
if (-not $cargo) {
    $cargoCommand = Get-Command cargo.exe -ErrorAction SilentlyContinue
    if ($cargoCommand) {
        $cargo = $cargoCommand.Source
    } else {
        $userBin = Join-Path ([Environment]::GetFolderPath('UserProfile')) '.cargo\bin'
        $userCargo = Join-Path $userBin 'cargo.exe'
        if (Test-Path -LiteralPath $userCargo -PathType Leaf) {
            $cargo = $userCargo
            $env:PATH = "$userBin;$env:PATH"
        }
    }
}
if (-not $cargo) { throw 'Rust not found. Install Rust with the MSVC toolchain; see README.md.' }
$distRoot = Join-Path $repoRoot '.local\dist'
$targetRoot = Join-Path $repoRoot '.local\target'
$base = 'local'
if ((Test-Path -LiteralPath (Join-Path $repoRoot '.git')) -and (Get-Command git.exe -ErrorAction SilentlyContinue)) {
    $base = git.exe rev-parse --short=8 HEAD
    if ($LASTEXITCODE -ne 0 -or $base -notmatch '^[0-9a-f]{8,40}$') { throw '无法读取当前构建基线。' }
}
if ($BuildTag) {
    if ($SkipBuild) { throw '新的构建批次不能复用旧二进制。' }
    # 同版本返工也隔离暂存区、更新包和独立 Relay 目录，不挪走或替换前一批。
    $distRoot = Join-Path $distRoot ($base + '+' + $BuildTag)
    if (Test-Path -LiteralPath $distRoot) { throw '本地构建批次已存在，请指定新的 BuildTag。' }
}
$clientBuildArgs = @()
if ($CrossOver) {
    # 试用包和正式包不能共用 -SkipBuild 记录，否则同版本可能打错渲染后端。
    if ($PackageLabel -or $Version -or $PSBoundParameters.ContainsKey('ReleaseNotesPath')) {
        throw 'CrossOver 仅生成当前版本的独立试用包，请勿指定版本、特别版标记或正式更新说明。'
    }
    $KeepVersion = $true
    $ClientOnly = $true
    $PackageLabel = 'crossover'
    $targetRoot = Join-Path $targetRoot 'crossover'
    $clientBuildArgs = @('--features', 'crossover')
} elseif ($PackageLabel -eq 'crossover') {
    throw '请用 -CrossOver 编译兼容版，不能只修改包名。'
}
$layout = 'windows-portable-v1'
$channel = if ($PackageLabel) { 'special' } else { 'win-x64' }
$variant = if ($PackageLabel) { $PackageLabel } else { '' }
$maxPackageSize = 512MB
$publicKey = Join-Path $repoRoot 'crates\netburrow-app\assets\update-public-key.bin'
if (-not (Test-Path -LiteralPath $publicKey -PathType Leaf) -or (Get-Item -LiteralPath $publicKey).Length -ne 32) {
    throw '缺少有效的更新公钥（32 字节）。请按 README 的首次配置步骤生成密钥；不要替换已有发行版本的公钥。'
}
$publicKeyHash = (Get-FileHash -LiteralPath $publicKey -Algorithm SHA256).Hash

if ($Version -and ($KeepVersion -or $SkipBuild)) {
    throw '-Version 不能与 -KeepVersion 或 -SkipBuild 同时使用。'
}
$manifestPath = Join-Path $repoRoot 'Cargo.toml'
$manifestText = [IO.File]::ReadAllText($manifestPath, [Text.Encoding]::UTF8)
$versionPattern = '(?m)(^\[workspace\.package\]\r?\nversion = ")([0-9]+\.[0-9]+\.[0-9]+)(")'
$versionMatch = [regex]::Match($manifestText, $versionPattern)
if (-not $versionMatch.Success) { throw '无法读取 Cargo.toml 中的 workspace 版本。' }
$currentVersion = $versionMatch.Groups[2].Value
if (-not $Version) {
    $Version = $currentVersion
    if (-not ($KeepVersion -or $SkipBuild)) {
        $parts = $currentVersion.Split('.')
        $Version = '{0}.{1}.{2}' -f $parts[0], $parts[1], ([long]$parts[2] + 1)
    }
}
if ([version]$Version -lt [version]$currentVersion) { throw '指定版本不能低于当前版本。' }
$appName = "NetBurrow-$Version"
if ($PackageLabel) {
    if ($ReleaseNotesPath) { throw '带特别版标记的包不能生成正式更新清单。' }
    $appName += "-$PackageLabel"
}
$appZip = Join-Path $distRoot "$appName-win-x64.zip"
$relayZip = Join-Path $distRoot "NetBurrow-$Version-relay-source.zip"
$relayStage = Join-Path $distRoot "NetBurrow-$Version-relay-source"
$updateDirectory = Join-Path $distRoot "updates\$Version"
if ($PackageLabel) { $updateDirectory += "-$PackageLabel" }
$feedName = 'releases.win-x64.json'
$feedPath = Join-Path $updateDirectory $feedName
$signaturePath = "$feedPath.sig"

function Read-ReleaseNotes {
    param([string]$NotesPath)

    if (-not (Test-Path -LiteralPath $NotesPath -PathType Leaf)) {
        throw "更新说明文件不存在：$NotesPath"
    }
    if ((Get-Item -LiteralPath $NotesPath).Length -gt 1MB) {
        throw '更新说明文件超过 1 MiB，请缩短说明。'
    }
    $strictUtf8 = [Text.UTF8Encoding]::new($false, $true)
    $notes = [IO.File]::ReadAllText($NotesPath, $strictUtf8).Trim() -replace '\r\n?', "`n"
    # 与 Rust chars()、Python len() 一致，UTF-16 代理对只计一个字符。
    $characterCount = 0
    for ($i = 0; $i -lt $notes.Length; $i++) {
        $characterCount++
        if ([char]::IsHighSurrogate($notes[$i]) -and $i + 1 -lt $notes.Length -and [char]::IsLowSurrogate($notes[$i + 1])) { $i++ }
    }
    if ([string]::IsNullOrWhiteSpace($notes) -or $characterCount -gt 12000) {
        throw '更新说明不能为空，且不能超过 12000 个字符。'
    }
    return $notes
}

# Validate before builds, version changes, or replacing existing package files.
$releaseNotes = $null
if ($PSBoundParameters.ContainsKey('ReleaseNotesPath')) {
    $releaseNotes = Read-ReleaseNotes -NotesPath $ReleaseNotesPath
    if (-not $SigningKeyPath) {
        if ($env:NETBURROW_UPDATE_SIGNING_KEY) {
            $SigningKeyPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($env:NETBURROW_UPDATE_SIGNING_KEY)
        } else {
            $SigningKeyPath = Join-Path $repoRoot '.local\keys\update-signing.key'
        }
    }
    if (-not (Test-Path -LiteralPath $SigningKeyPath -PathType Leaf) -or (Get-Item -LiteralPath $SigningKeyPath).Length -ne 32) {
        throw '正式更新包需要原发行密钥（32 字节私钥种子）。请设置 -SigningKeyPath 或 NETBURROW_UPDATE_SIGNING_KEY；缺失时不可重新生成替代密钥。'
    }
}
$licenseFiles = @('LICENSE', 'THIRD_PARTY_LICENSES.txt')
foreach ($name in $licenseFiles) {
    if (-not (Test-Path -LiteralPath (Join-Path $repoRoot $name) -PathType Leaf)) {
        throw "Missing required license file: $name"
    }
}

function Write-ReleaseInstructions {
    if ($null -eq $releaseNotes) { return }
    Write-Output '公开发行仓库：https://github.com/stmluyuer/NetBurrow/releases'
    Write-Output "创建标签 v$Version 的 Draft Release，Windows 只上传以下三个文件，确认附件齐全后发布为 Latest："
    Write-Output "  $appZip"
    Write-Output "  $feedPath"
    Write-Output "  $signaturePath"
    Write-Output '不要修改已签名清单，不要上传私钥、relay-source.zip、配置、日志或整个 dist 目录。'
}

function Remove-DistItem {
    param([Parameter(Mandatory = $true)][string]$Path)

    $fullPath = [IO.Path]::GetFullPath($Path)
    $fullDist = [IO.Path]::GetFullPath($distRoot).TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
    $distPrefix = $fullDist + [IO.Path]::DirectorySeparatorChar
    if ($fullPath -eq $fullDist -or -not $fullPath.StartsWith($distPrefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "拒绝删除 dist 目录外的路径：$fullPath"
    }
    if (Test-Path -LiteralPath $fullPath) {
        Remove-Item -LiteralPath $fullPath -Force -Recurse
    }
}

function Invoke-Cargo {
    $Arguments = @($args)
    if ($Offline) { $Arguments += '--offline' }

    & $cargo @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Cargo 命令失败：cargo $($Arguments -join ' ')"
    }
}

function Write-PortableZip {
    param([string]$Source, [string]$Destination)
    Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
    $archive = [IO.Compression.ZipFile]::Open($Destination, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in Get-ChildItem -LiteralPath $Source -File -Recurse) {
            $entryName = $file.FullName.Substring($Source.Length + 1).Replace('\', '/')
            [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $entryName, [IO.Compression.CompressionLevel]::Optimal) | Out-Null
        }
    } finally {
        $archive.Dispose()
    }
}

function Confirm-ClientZip {
    param([string]$Path, [string[]]$BinaryHashes, [string]$ReadmeHash)

    # 只检查 Windows 客户端；Relay 源码包不使用这份文件表。
    $expected = @{
        'NetBurrow.exe' = $BinaryHashes[0]
        'runtime/netburrow-injector.exe' = $BinaryHashes[1]
        'runtime/netburrow_hook.dll' = $BinaryHashes[2]
        'README.txt' = $ReadmeHash
    }
    $archive = [IO.Compression.ZipFile]::OpenRead($Path)
    try {
        if ($archive.Entries.Count -ne $expected.Count) { throw '客户端 ZIP 必须恰好有四个文件。' }
        $total = 0L
        foreach ($entry in $archive.Entries) {
            $name = $entry.FullName
            # 不使用 GetEntry：同名条目必须逐项拒绝，大小写也应精确匹配。
            # 高位是 Unix 文件类型；低位排除卷标、目录、设备和重解析点。
            $unixType = ($entry.ExternalAttributes -shr 16) -band 0xF000
            if ($expected.Keys -cnotcontains $name -or ($entry.ExternalAttributes -band 0x458) -ne 0 -or
                $unixType -notin @(0, 0x8000)) {
                throw "客户端 ZIP 有重复、非普通文件或未知路径：$name"
            }
            $total += $entry.Length
            if ($entry.Length -le 0 -or $total -gt $maxPackageSize -or
                ($name -like 'runtime/*' -and $entry.Length -gt 64MB) -or
                ($name -eq 'README.txt' -and $entry.Length -gt 64KB)) {
                throw "客户端 ZIP 内的文件大小不符合限制：$name"
            }
            $stream = $entry.Open()
            try {
                $hash = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash
            } finally {
                $stream.Dispose()
            }
            if ($hash -ne $expected[$name]) { throw "客户端 ZIP 内容与构建产物不一致：$name" }
            $expected.Remove($name)
        }
    } finally {
        $archive.Dispose()
    }
}

New-Item -ItemType Directory -Force -Path $distRoot | Out-Null

$appBinary = Join-Path $targetRoot 'x86_64-pc-windows-msvc\release\NetBurrow.exe'
$signBinary = Join-Path $targetRoot 'x86_64-pc-windows-msvc\release\sign-update.exe'
$injectorBinary = Join-Path $targetRoot 'i686-pc-windows-msvc\release\netburrow-injector.exe'
$hookDll = Join-Path $targetRoot 'i686-pc-windows-msvc\release\netburrow_hook.dll'
$buildRecord = Join-Path $targetRoot 'package-build.json'
if ($BuildTag) { $buildRecord = Join-Path $distRoot 'package-build.json' }
if ($null -ne $releaseNotes) {
    # Validate the signing pair before changing versions or replacing release files.
    Invoke-Cargo build --release --locked --target-dir $targetRoot --target x86_64-pc-windows-msvc -p netburrow-app --bin sign-update
    $keyCheckSignature = [IO.Path]::GetTempFileName()
    try {
        & $signBinary sign $SigningKeyPath $publicKey $ReleaseNotesPath $keyCheckSignature
        if ($LASTEXITCODE -ne 0) { throw '更新私钥与内置公钥不匹配，或无法读取签名材料。' }
    } finally {
        Remove-Item -LiteralPath $keyCheckSignature -Force -ErrorAction SilentlyContinue
    }
}
if ($Version -ne $currentVersion) {
    $updatedManifest = [regex]::Replace($manifestText, $versionPattern, ('${1}' + $Version + '${3}'))
    [IO.File]::WriteAllText($manifestPath, $updatedManifest, [Text.UTF8Encoding]::new($false))
    Write-Host "版本：$currentVersion -> $Version（失败后可使用 -KeepVersion 重试）"
}

if (-not $SkipBuild) {
    # Refresh workspace package versions in Cargo.lock without updating dependencies.
    Invoke-Cargo metadata --format-version 1 | Out-Null
    # 同一源码基线下也可能多次试打包。不要把尚未提交的工作树冒充成纯提交版本。
    $suffix = if ($BuildTag) { $BuildTag } else { [Guid]::NewGuid().ToString('N').Substring(0, 8) }
    $buildId = $base + '+' + $suffix
    # 先固定两件 x86 文件，再把这次构建的身份交给 x64；压缩后仍使用同一组摘要核对。
    Invoke-Cargo build --release --locked --target-dir $targetRoot --target i686-pc-windows-msvc -p netburrow-injector -p netburrow-hook
    $injectorHash = (Get-FileHash -LiteralPath $injectorBinary -Algorithm SHA256).Hash.ToLowerInvariant()
    $hookHash = (Get-FileHash -LiteralPath $hookDll -Algorithm SHA256).Hash.ToLowerInvariant()
    $buildEnvironment = @{
        NETBURROW_BUILD_ID = $buildId
        NETBURROW_WINDOWS_CHANNEL = $channel
        NETBURROW_INJECTOR_SHA256 = $injectorHash
        NETBURROW_HOOK_SHA256 = $hookHash
        NETBURROW_INJECTOR_SIZE = (Get-Item -LiteralPath $injectorBinary).Length.ToString([Globalization.CultureInfo]::InvariantCulture)
        NETBURROW_HOOK_SIZE = (Get-Item -LiteralPath $hookDll).Length.ToString([Globalization.CultureInfo]::InvariantCulture)
    }
    $previousEnvironment = @{}
    try {
        foreach ($name in $buildEnvironment.Keys) {
            $previousEnvironment[$name] = [Environment]::GetEnvironmentVariable($name)
            [Environment]::SetEnvironmentVariable($name, $buildEnvironment[$name])
        }
        Invoke-Cargo build --release --locked --target-dir $targetRoot --target x86_64-pc-windows-msvc -p netburrow-app --bin NetBurrow @clientBuildArgs
    } finally {
        foreach ($name in $previousEnvironment.Keys) {
            if ($null -eq $previousEnvironment[$name]) {
                Remove-Item -LiteralPath "Env:$name"
            } else {
                [Environment]::SetEnvironmentVariable($name, $previousEnvironment[$name])
            }
        }
    }
    $appHash = (Get-FileHash -LiteralPath $appBinary -Algorithm SHA256).Hash.ToLowerInvariant()
    $hashes = @($appHash, $injectorHash, $hookHash)
    @{
        layout = $layout; target = 'win-x64'; channel = $channel; variant = $variant
        version = $Version; buildId = $buildId; hashes = $hashes; publicKeyHash = $publicKeyHash
    } | ConvertTo-Json | Set-Content -LiteralPath $buildRecord -Encoding UTF8
} else {
    if (-not (Test-Path -LiteralPath $buildRecord)) { throw '请先正常打包一次，再使用 -SkipBuild。' }
    $record = Get-Content -LiteralPath $buildRecord -Raw -Encoding UTF8 | ConvertFrom-Json
    $buildId = $record.buildId
    $hashes = @($appBinary, $injectorBinary, $hookDll | ForEach-Object { (Get-FileHash -LiteralPath $_ -Algorithm SHA256).Hash })
    if ($record.layout -cne $layout -or $record.target -cne 'win-x64' -or
        $record.channel -cne $channel -or $record.variant -cne $variant -or
        $buildId -cnotmatch "^$base\+[0-9a-f]{8}$" -or $record.version -ne $Version -or
        ($record.hashes -join ',') -ne ($hashes -join ',') -or $record.publicKeyHash -ne $publicKeyHash) {
        throw '现有产物与便携布局、构建批次、版本、变体或更新公钥记录不一致，请使用 -KeepVersion 重新构建。'
    }
}

foreach ($artifact in @($appBinary, $injectorBinary, $hookDll)) {
    if (-not (Test-Path -LiteralPath $artifact -PathType Leaf)) {
        throw "缺少构建产物：$artifact"
    }
}

$scratch = Join-Path $distRoot ('.package-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $scratch | Out-Null
try {
    $appStage = Join-Path $scratch 'client'
    $runtime = Join-Path $appStage 'runtime'
    New-Item -ItemType Directory -Path $runtime -Force | Out-Null
    Copy-Item -LiteralPath $appBinary -Destination (Join-Path $appStage 'NetBurrow.exe')
    Copy-Item -LiteralPath $injectorBinary -Destination (Join-Path $runtime 'netburrow-injector.exe')
    Copy-Item -LiteralPath $hookDll -Destination (Join-Path $runtime 'netburrow_hook.dll')
    $updateHint = if ($PackageLabel) {
        '此试用包不使用正式版应用内更新。请完整解压新包，不要混用不同版本的文件。'
    } else {
        '在“设置 → 关于”下载更新。完全退出游戏后，点击“重启并更新”。准备就绪后，工具会自动断开联机并重启。'
    }
    $readme = @"
将压缩包完整解压到单独的文件夹，双击 NetBurrow.exe。请保留 runtime 文件夹。

设置、日志和诊断保存在当前用户的 %LOCALAPPDATA%\NetBurrow。可在资源管理器地址栏输入此路径。删除程序文件夹不会删除这些数据。请勿分享配置、组码或完整内存转储。

$updateHint

如果新版无法启动，请退出工具和游戏，从发行页重新下载并完整解压到新文件夹。无需复制设置。移动程序后如需登录时启动，请在新位置重新指定。

发行页：https://github.com/stmluyuer/NetBurrow/releases
"@
    $utf8 = [Text.UTF8Encoding]::new($false)
    $readmePath = Join-Path $appStage 'README.txt'
    [IO.File]::WriteAllText($readmePath, $readme, $utf8)
    $readmeHash = (Get-FileHash -LiteralPath $readmePath -Algorithm SHA256).Hash
    Get-ChildItem -LiteralPath $appStage -File -Recurse | Where-Object { $_.LastWriteTime.Year -lt 1980 -or $_.LastWriteTime.Year -gt 2107 } | ForEach-Object { $_.LastWriteTime = Get-Date }
    $stagedZip = Join-Path $scratch ([IO.Path]::GetFileName($appZip))
    Write-PortableZip -Source $appStage -Destination $stagedZip
    $zipFile = Get-Item -LiteralPath $stagedZip
    if ($zipFile.Length -le 0 -or $zipFile.Length -gt $maxPackageSize) { throw '客户端 ZIP 为空或超过 512 MiB。' }
    Confirm-ClientZip -Path $stagedZip -BinaryHashes $hashes -ReadmeHash $readmeHash
    $digest = (Get-FileHash -LiteralPath $stagedZip -Algorithm SHA256).Hash.ToLowerInvariant()
    $receiptPath = [IO.Path]::ChangeExtension($stagedZip, '.build.txt')
    $receipt = "$($zipFile.Name)`nBuild: $buildId`nBytes: $($zipFile.Length)`nSHA256: $digest`n"
    [IO.File]::WriteAllText($receiptPath, $receipt, $utf8)

    if ($null -ne $releaseNotes) {
        $stagedUpdates = Join-Path $scratch 'updates'
        New-Item -ItemType Directory -Path $stagedUpdates | Out-Null
        $stagedFeed = Join-Path $stagedUpdates $feedName
        $json = [ordered]@{
            platform = 'win-x64'; version = $Version; notes = $releaseNotes
            filename = $zipFile.Name; size = $zipFile.Length; sha256 = $digest
        } | ConvertTo-Json
        [IO.File]::WriteAllText($stagedFeed, $json + "`n", $utf8)
        if ((Get-Item -LiteralPath $stagedFeed).Length -gt 1MB) { throw '生成的更新清单超过 1 MiB。' }
        & $signBinary sign $SigningKeyPath $publicKey $stagedFeed "$stagedFeed.sig"
        if ($LASTEXITCODE -ne 0) { throw '更新清单签名失败，禁止发布本次产物。' }
        & $signBinary verify $publicKey $stagedFeed "$stagedFeed.sig"
        if ($LASTEXITCODE -ne 0) { throw '更新清单签名验证失败，禁止发布本次产物。' }
    }

    # 全部定稿后才替换。未签名重打同版本也要撤下原清单，避免配给另一份 ZIP。
    Remove-DistItem $updateDirectory
    Move-Item -LiteralPath $stagedZip -Destination $appZip -Force
    Move-Item -LiteralPath $receiptPath -Destination ([IO.Path]::ChangeExtension($appZip, '.build.txt')) -Force
    if ($null -ne $releaseNotes) {
        New-Item -ItemType Directory -Path (Split-Path -Parent $updateDirectory) -Force | Out-Null
        Move-Item -LiteralPath $stagedUpdates -Destination $updateDirectory
    }
} finally {
    Remove-DistItem $scratch
}
Write-Output "已生成：$appZip"
Write-Output "Build: $buildId"
Write-Output "SHA256 $digest"
if ($ClientOnly) {
    Write-ReleaseInstructions
    return
}

Remove-DistItem $relayStage
Remove-DistItem $relayZip
New-Item -ItemType Directory -Force -Path $relayStage | Out-Null
[IO.File]::WriteAllText((Join-Path $relayStage 'BUILD.txt'), "NetBurrow Relay source $Version`nBuild: $buildId`n", [Text.UTF8Encoding]::new($false))
$relayManifest = @'
[workspace]
resolver = "3"
members = ["crates/netburrow-protocol", "crates/netburrow-relay"]
default-members = ["crates/netburrow-relay"]

[workspace.package]
version = "__PACKAGE_VERSION__"
edition = "2024"
publish = false
license = "MIT"

[workspace.dependencies]
netburrow-protocol = { path = "crates/netburrow-protocol" }
tokio = { version = "=1.52.3", features = ["rt-multi-thread", "macros", "net", "io-util", "sync", "time", "signal"] }
getrandom = "=0.3.4"
serde = { version = "=1.0.228", features = ["derive"] }
serde_json = "=1.0.150"
quinn = { version = "=0.11.12", default-features = false, features = ["runtime-tokio", "rustls-ring"] }
rustls = { version = "=0.23.46", default-features = false, features = ["ring", "std"] }
tokio-rustls = { version = "=0.26.4", default-features = false, features = ["ring"] }
rcgen = { version = "=0.14.8", default-features = false, features = ["ring"] }
base64 = "=0.23.1"
subtle = "=2.6.1"

[profile.release]
lto = "thin"
codegen-units = 1
strip = "debuginfo"
'@
$relayManifest = $relayManifest.Replace('__PACKAGE_VERSION__', $Version)
Set-Content -LiteralPath (Join-Path $relayStage 'Cargo.toml') -Value $relayManifest -Encoding UTF8
New-Item -ItemType Directory -Force -Path (Join-Path $relayStage 'crates') | Out-Null
Copy-Item -LiteralPath (Join-Path $repoRoot 'crates\netburrow-protocol') -Destination (Join-Path $relayStage 'crates\netburrow-protocol') -Recurse -Force
Copy-Item -LiteralPath (Join-Path $repoRoot 'crates\netburrow-relay') -Destination (Join-Path $relayStage 'crates\netburrow-relay') -Recurse -Force
New-Item -ItemType Directory -Force -Path (Join-Path $relayStage 'docs') | Out-Null
Copy-Item -LiteralPath (Join-Path $repoRoot 'docs\server-ai-handoff.md') -Destination (Join-Path $relayStage 'docs\server-ai-handoff.md') -Force
Copy-Item -LiteralPath (Join-Path $repoRoot 'Cargo.lock') -Destination (Join-Path $relayStage 'Cargo.lock') -Force
foreach ($name in $licenseFiles) {
    Copy-Item -LiteralPath (Join-Path $repoRoot $name) -Destination (Join-Path $relayStage $name) -Force
}
Invoke-Cargo metadata --format-version 1 --manifest-path (Join-Path $relayStage 'Cargo.toml') | Out-Null
Get-ChildItem -LiteralPath $relayStage -File -Recurse | Where-Object { $_.LastWriteTime.Year -lt 1980 -or $_.LastWriteTime.Year -gt 2107 } | ForEach-Object { $_.LastWriteTime = Get-Date }
Write-PortableZip -Source $relayStage -Destination $relayZip

Write-Output "已生成：$relayZip"
Write-ReleaseInstructions

# Builds SSD Reader without Gradle: Rust core -> resources -> Java -> APK.
#   .\build.ps1 -Sdk C:\path\to\android-sdk -Jdk C:\path\to\jdk
param(
    [Parameter(Mandatory)][string]$Sdk,
    [Parameter(Mandatory)][string]$Jdk
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$out = Join-Path $root 'build'

function Invoke-Tool {
    param([string]$Exe, [string[]]$Arguments)
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$(Split-Path $Exe -Leaf) failed (exit code $LASTEXITCODE)" }
}
function Get-Newest {
    param([string]$Path)
    $dir = Get-ChildItem $Path -Directory | Sort-Object { [version](($_.Name -replace '^android-', '') -replace '^(\d+)$', '$1.0') } | Select-Object -Last 1
    if (-not $dir) { throw "Nothing found in $Path" }
    $dir.FullName
}

$tools = Get-Newest "$Sdk\build-tools"
$platform = Join-Path (Get-Newest "$Sdk\platforms") 'android.jar'
$ndk = Join-Path (Get-Newest "$Sdk\ndk") 'toolchains\llvm\prebuilt\windows-x86_64\bin'
$env:JAVA_HOME = $Jdk
$bin = Join-Path $Jdk 'bin'

if (Test-Path $out) { Remove-Item $out -Recurse -Force }
$null = New-Item -ItemType Directory "$out\gen", "$out\classes", "$out\apk\lib\arm64-v8a"

# 1. Rust core
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = Join-Path $ndk 'aarch64-linux-android29-clang.cmd'
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS = '-C link-arg=-Wl,-z,max-page-size=16384'
Invoke-Tool cargo @('build', '--release', '--offline', '--manifest-path', "$root\core\Cargo.toml", '--target', 'aarch64-linux-android')
Copy-Item "$root\core\target\aarch64-linux-android\release\libssdcore.so" "$out\apk\lib\arm64-v8a\"

# 2. Resources and manifest
Invoke-Tool "$tools\aapt2.exe" @('compile', '--dir', "$root\app\res", '-o', "$out\res.zip")
Invoke-Tool "$tools\aapt2.exe" @('link', '-I', $platform, '--manifest', "$root\app\AndroidManifest.xml", '--java', "$out\gen", '-o', "$out\base.apk", "$out\res.zip")

# 3. Java
$sources = Get-ChildItem "$root\app\java", "$out\gen" -Recurse -Filter *.java | ForEach-Object FullName
Invoke-Tool "$bin\javac.exe" (@('--release', '17', '-encoding', 'UTF-8', '-Xlint:all,-options,-deprecation', '-cp', $platform, '-d', "$out\classes") + $sources)
$classes = Get-ChildItem "$out\classes" -Recurse -Filter *.class | ForEach-Object FullName
Invoke-Tool "$tools\d8.bat" (@('--release', '--min-api', '29', '--lib', $platform, '--output', "$out\apk") + $classes)

# 4. Package, align, sign
Copy-Item "$out\base.apk" "$out\unaligned.apk"
Invoke-Tool "$bin\jar.exe" @('--update', '--no-compress', '--file', "$out\unaligned.apk", '-C', "$out\apk", '.')
Invoke-Tool "$tools\zipalign.exe" @('-P', '16', '-f', '4', "$out\unaligned.apk", "$out\aligned.apk")
# Local test key, kept so that later builds install over earlier ones.
$key = "$root\test.keystore"
if (-not (Test-Path $key)) {
    Invoke-Tool "$bin\keytool.exe" @('-genkeypair', '-keystore', $key, '-storepass', 'android', '-alias', 'test', '-keyalg', 'RSA', '-keysize', '3072', '-validity', '10000', '-dname', 'CN=SSD Reader Test')
}
Invoke-Tool "$tools\apksigner.bat" @('sign', '--ks', $key, '--ks-pass', 'pass:android', '--out', "$root\ssd-reader.apk", "$out\aligned.apk")
Invoke-Tool "$tools\apksigner.bat" @('verify', "$root\ssd-reader.apk")
"Done: $root\ssd-reader.apk"

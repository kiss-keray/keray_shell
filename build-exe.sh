#!/bin/bash
set -euo pipefail

cd "$(dirname "$0")"

TARGET="x86_64-pc-windows-gnu"
for tool in node pnpm cargo rustup x86_64-w64-mingw32-gcc x86_64-w64-mingw32-windres wixl wixl-heat msibuild curl; do
  if ! command -v "$tool" >/dev/null; then
    printf '找不到 %s。macOS 的交叉编译及打包工具可用 brew install mingw-w64 msitools 安装。\n' "$tool" >&2
    exit 1
  fi
done
if ! rustup target list --installed | grep -Fx "$TARGET" >/dev/null; then
  printf '请先运行 rustup target add %s\n' "$TARGET" >&2
  exit 1
fi

APP_NAME="$(node -p "require('./package.json').name")"
VERSION="$(node -p "require('./src-tauri/tauri.conf.json').version")"
# MSI 的 ProductVersion 使用数字版本，文件名保留完整版本号。
MSI_VERSION="${VERSION%%[-+]*}"
CARGO_OUTPUT="$(cargo metadata --manifest-path src-tauri/Cargo.toml --locked --no-deps --format-version 1 \
  | node -p "JSON.parse(require('node:fs').readFileSync(0, 'utf8')).target_directory")"
RELEASE_DIR="$CARGO_OUTPUT/$TARGET/release"
MSI_DIR="$RELEASE_DIR/bundle/msi"
MSI_NAME="${APP_NAME}_${VERSION}_x64_zh-CN.msi"

# Tauri 负责前端和 Windows 应用构建，macOS 上由 wixl 生成 MSI。
CARGO_TARGET_DIR="$CARGO_OUTPUT" \
  CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
  pnpm tauri build --target "$TARGET" --no-bundle -- --locked

mkdir -p "$MSI_DIR"
stage="$(mktemp -d "$MSI_DIR/.build.XXXXXX")"
trap 'rm -rf -- "$stage"' EXIT

# 安装后让加载器和 agents 目录与应用 exe 同级。
cp "$RELEASE_DIR/${APP_NAME}.exe" "$RELEASE_DIR/WebView2Loader.dll" \
  src-tauri/icons/icon.ico scripts/windows-installer.wxs "$stage/"
cp -R agents "$stage/"

(
  cd "$stage"
  curl --fail --silent --show-error --location --retry 3 --max-time 120 \
    --proto '=https' --proto-redir '=https' \
    'https://go.microsoft.com/fwlink/p/?LinkId=2124703' -o MicrosoftEdgeWebview2Setup.exe

  # 自动收录 agents 下的新增资源，并保留它们的安装目录结构。
  find ./agents -type f ! -name .DS_Store | LC_ALL=C sort \
    | wixl-heat --prefix ./ --directory-ref INSTALLDIR --component-group AgentFiles \
        --var var.SourceDir --win64 >agent-files.wxs

  wixl --arch x64 --output "$MSI_NAME" \
    -D "AppName=$APP_NAME" -D "MsiVersion=$MSI_VERSION" -D SourceDir=. -D Win64=yes \
    windows-installer.wxs agent-files.wxs

  # 用 msibuild 登记嵌入的 WebView2 安装动作。3074 指定以系统权限延迟执行二进制流。
  msibuild "$MSI_NAME" \
    -q "INSERT INTO CustomAction (Action, Type, Source, Target)
        VALUES ('InstallWebView2', 3074, 'WebView2Bootstrapper', '/silent /install')" \
    -q "UPDATE Property SET Value = 'RELATED_KERAY_SHELL;WEBVIEW2_MACHINE;WEBVIEW2_USER'
        WHERE Property = 'SecureCustomProperties'" \
    -s "$APP_NAME" Keray 'x64;2052'
)

mv -f "$stage/$MSI_NAME" "$MSI_DIR/$MSI_NAME"
printf 'Windows x64 MSI 已生成\n%s\n' "$MSI_DIR/$MSI_NAME"

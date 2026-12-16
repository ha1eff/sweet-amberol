#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Cross-build a portable Windows x86-64 archive from a Linux host.
set -euo pipefail

cd "$(dirname "$0")/.."
: "${UCRT64_SDK:?Set UCRT64_SDK to the extracted MSYS2 ucrt64 directory}"
: "${LLVM_MINGW:?Set LLVM_MINGW to the UCRT llvm-mingw toolchain directory}"
: "${WINE:=wine64}"
: "${MESON_BUILD_DIR:=build}"

sdk=$(realpath "$UCRT64_SDK")
llvm=$(realpath "$LLVM_MINGW")
build=$(realpath "$MESON_BUILD_DIR")
target=x86_64-pc-windows-gnullvm
version=$(sed -n "s/^[[:space:]]*version:[[:space:]]*'\([^']*\)'.*/\1/p" meson.build)
release="sweet-amberol_${version#20}-windows-x86_64-portable"
objdump="$llvm/bin/llvm-objdump"

# Meson builds the platform-independent GTK resources and catalogs on Linux.
meson compile -C "$build"
export CARGO_TARGET_DIR="$build/windows-cargo"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER="$llvm/bin/x86_64-w64-mingw32-clang"
export CC_x86_64_pc_windows_gnullvm="$CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER"
export AR_x86_64_pc_windows_gnullvm="$llvm/bin/llvm-ar"
export MINGW_PREFIX="$sdk" GETTEXT_DIR="$sdk"
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_ALLOW_SYSTEM_LIBS=1
export PKG_CONFIG_LIBDIR="$sdk/lib/pkgconfig:$sdk/share/pkgconfig"
export PKG_CONFIG_SYSROOT_DIR="$(dirname "$sdk")"
cargo build --locked --release --target "$target"

mkdir -p "$PWD/dist"
work=$(mktemp -d "$PWD/dist/.windows.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
stage="$work/$release"
plugins="$stage/lib/gstreamer-1.0"
pixbuf="$stage/lib/gdk-pixbuf-2.0/2.10.0"
mkdir -p "$plugins" "$pixbuf/loaders" "$stage/share/amberol" \
    "$stage/share/glib-2.0/schemas" "$stage/share/locale" "$stage/share/icons"

cp "$CARGO_TARGET_DIR/$target/release/amberol.exe" "$stage/Sweet Amberol.exe"
cp "$build/src/amberol.gresource" "$stage/share/amberol/"
cp data/io.bassi.Amberol.gschema.xml "$stage/share/glib-2.0/schemas/"
# GTK's native file chooser still initializes its FileChooser settings; without
# the GTK schemas the process aborts as soon as a file dialog is opened.
cp "$sdk"/share/glib-2.0/schemas/org.gtk.gtk4.Settings.*.gschema.xml \
    "$stage/share/glib-2.0/schemas/"
glib-compile-schemas --strict "$stage/share/glib-2.0/schemas"

for catalog in "$build"/po/*/LC_MESSAGES/amberol.mo; do
    language=${catalog#"$build/po/"}
    install -Dm644 "$catalog" "$stage/share/locale/$language"
done
for theme in Adwaita AdwaitaLegacy hicolor; do
    cp -a "$sdk/share/icons/$theme" "$stage/share/icons/"
done
cp -a data/icons/hicolor/. "$stage/share/icons/hicolor/"

# GStreamer discovers these plug-ins at runtime; they are not EXE imports.
gst_plugins=(app audioconvert audiofx audioparsers audiorate audioresample autodetect
    coreelements gio playback typefindfunctions volume level replaygain
    adpcmdec aiff alaw auparse faad flac id3demux isomp4 libav matroska mpg123
    mulaw musepack ogg opus opusparse rawparse taglib vorbis wavpack wavparse
    directsound wasapi wasapi2)
for name in "${gst_plugins[@]}"; do
    cp "$sdk/lib/gstreamer-1.0/libgst$name.dll" "$plugins/"
done

for name in jpeg png; do
    cp "$sdk/lib/gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader-$name.dll" "$pixbuf/loaders/"
done
cp "$sdk/lib/gdk-pixbuf-2.0/2.10.0/loaders/pixbufloader_svg.dll" "$pixbuf/loaders/"

# Also resolve dependencies of the helpers and dynamically loaded plug-ins.
# An import not provided by the SDK/toolchain must be a Windows system DLL.
cp "$sdk/bin/gdk-pixbuf-query-loaders.exe" "$stage/"
declare -A checked sdk_dlls
for library in "$sdk"/bin/*.dll; do
    filename=${library##*/}
    sdk_dlls[${filename,,}]=$library
done
files=("$stage"/*.exe "$plugins"/*.dll "$pixbuf/loaders"/*.dll)
for ((index = 0; index < ${#files[@]}; index++)); do
    imports=$("$objdump" -p "${files[index]}" | awk '/DLL Name:/ {print tolower($3)}')
    for dll in $imports; do
        if [[ ${checked[$dll]+yes} ]]; then continue; fi
        checked[$dll]=1
        if [[ ${sdk_dlls[$dll]+yes} ]]; then
            source=${sdk_dlls[$dll]}
        elif [[ -f "$llvm/x86_64-w64-mingw32/bin/$dll" ]]; then
            source="$llvm/x86_64-w64-mingw32/bin/$dll"
        else
            case "$dll" in
                api-ms-win-*|ext-ms-win-*|advapi32.dll|avrt.dll|bcrypt.dll|bcryptprimitives.dll|cfgmgr32.dll|\
                comctl32.dll|comdlg32.dll|crypt32.dll|d2d1.dll|d3d11.dll|d3d12.dll|d3d9.dll|dbghelp.dll|\
                dcomp.dll|dnsapi.dll|dsound.dll|dwmapi.dll|dwrite.dll|dxgi.dll|dxva2.dll|gdi32.dll|gdiplus.dll|\
                hid.dll|imm32.dll|iphlpapi.dll|kernel32.dll|ksuser.dll|mf.dll|mfplat.dll|mfreadwrite.dll|\
                mmdevapi.dll|mpr.dll|msimg32.dll|msvcrt.dll|msvcp_win.dll|mswsock.dll|ncrypt.dll|ntdll.dll|\
                ole32.dll|oleaut32.dll|opengl32.dll|powrprof.dll|psapi.dll|rpcrt4.dll|secur32.dll|setupapi.dll|\
                shcore.dll|shell32.dll|shlwapi.dll|strmiids.dll|ucrtbase.dll|user32.dll|userenv.dll|usp10.dll|\
                uxtheme.dll|version.dll|winhttp.dll|wininet.dll|winmm.dll|winspool.drv|wldap32.dll|ws2_32.dll|\
                wsock32.dll|wtsapi32.dll)
                    continue ;;
                *) printf 'Missing %s (imported by %s)\n' "$dll" "${files[index]}" >&2; exit 1 ;;
            esac
        fi
        cp "$source" "$stage/$dll"
        files+=("$stage/$dll")
    done
done

# Full paths are needed when querying under Wine. Make the recorded paths
# relative to the bundle so the same cache works after extracting elsewhere.
(
    cd "$stage"
    arguments=()
    for loader in "$pixbuf"/loaders/*.dll; do
        arguments+=("lib\\gdk-pixbuf-2.0\\2.10.0\\loaders\\${loader##*/}")
    done
    WINEDEBUG=-all "$WINE" ./gdk-pixbuf-query-loaders.exe "${arguments[@]}" > "$work/loaders.raw"
)
tr -d '\r' < "$work/loaders.raw" \
    | sed -E 's@^".*(lib\\\\gdk-pixbuf-2\.0\\\\2\.10\.0\\\\loaders\\\\[^" ]+)"$@"\1"@' \
    > "$pixbuf/loaders.cache"
for format in jpeg png svg; do
    grep -q "^\"$format\" " "$pixbuf/loaders.cache"
done
rm -- "$stage/gdk-pixbuf-query-loaders.exe"

cp -a LICENSES "$stage/"
cp -a "$sdk/share/licenses" "$stage/LICENSES/MSYS2"
cp "$llvm/LICENSE.TXT" "$stage/LICENSES/LLVM-MinGW.txt"
if [[ -n ${MSYS2_PACKAGE_MANIFEST:-} ]]; then
    cp "$MSYS2_PACKAGE_MANIFEST" "$stage/LICENSES/MSYS2-packages.sha256"
fi
cat > "$stage/README.txt" <<'EOF'
Sweet Amberol for Windows 10/11 x86-64

Extract the entire ZIP to a writable folder and open Sweet Amberol.exe.
No installer is needed. Keep the DLLs, lib and share folders with the EXE.
The data folder created on first launch stores settings, library and cache.
Linux MPRIS integration is not available on Windows.

Application source: https://github.com/ha1eff/sweet-amberol
Runtime packages and source recipes: https://github.com/msys2/MINGW-packages
LLVM-MinGW: https://github.com/mstorsjo/llvm-mingw
EOF

(cd "$work" && zip -qr "$release.zip" "$release")
mv "$work/$release.zip" "$PWD/dist/$release.zip"
printf '%s\n' "$PWD/dist/$release.zip"

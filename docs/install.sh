#!/bin/sh
set -eu

channel=
install_dir=${XCMD_INSTALL_DIR:-"$HOME/.local/bin"}
while [ "$#" -gt 0 ]; do
    case "$1" in
        --channel)
            [ "$#" -ge 2 ] || { echo "Missing value for --channel" >&2; exit 1; }
            channel=$2
            shift 2
            ;;
        *) echo "Unknown argument: $1" >&2; exit 1 ;;
    esac
done
if [ -z "$channel" ] && [ -f "$install_dir/.xcmd-release" ]; then
    IFS= read -r channel < "$install_dir/.xcmd-release" || {
        echo "Cannot read the installed release channel" >&2; exit 1;
    }
    [ -n "$channel" ] || { echo "Invalid installed release channel" >&2; exit 1; }
fi
channel=${channel:-prerelease}
[ "$channel" != stable ] || channel=release
case "$channel" in release|prerelease) ;; *) echo "Channel must be release or prerelease" >&2; exit 1 ;; esac

case "$(uname -s):$(uname -m)" in
    Linux:x86_64) target=x86_64-unknown-linux-gnu ;;
    Darwin:arm64) target=aarch64-apple-darwin ;;
    *) echo "No xcmd release is available for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac
for tool in curl tar awk sed mktemp; do
    command -v "$tool" >/dev/null 2>&1 || { echo "Required tool not found: $tool" >&2; exit 1; }
done
if command -v sha256sum >/dev/null 2>&1; then
    checksum() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
    checksum() { shasum -a 256 "$1" | awk '{print $1}'; }
else
    echo "Install sha256sum or shasum to verify the download" >&2
    exit 1
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/xcmd-install.XXXXXXXX")
stage=
committing=0
: > "$tmp/backed-up"
: > "$tmp/installed"
cleanup() {
    result=$?
    trap - EXIT HUP INT TERM
    if [ "$committing" -eq 1 ]; then
        echo "Installation failed; restoring previous files." >&2
        restore_failed=0
        while IFS= read -r file; do
            rm -f "$install_dir/$file" || restore_failed=1
        done < "$tmp/installed"
        while IFS= read -r file; do
            mv "$stage/backup/$file" "$install_dir/$file" || restore_failed=1
        done < "$tmp/backed-up"
        if [ "$restore_failed" -ne 0 ]; then
            echo "Could not restore every file; backups remain in $stage" >&2
            stage=
        fi
    fi
    if [ -n "$stage" ]; then rm -rf "$stage"; fi
    rm -rf "$tmp"
    exit "$result"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
api=https://api.github.com/repos/xcmd-io/xcmd/releases
if [ "$channel" = prerelease ]; then api=$api/tags/prerelease; else api=$api/latest; fi
curl -fsSL --connect-timeout 15 --max-time 60 -H 'Accept: application/vnd.github+json' \
    -H 'User-Agent: xcmd-installer' "$api" > "$tmp/release.json"
# Read the direct fields of each object in the release's assets array.
awk -v suffix="-$target.tar.gz" '
    function string(    c, escaped, out) {
        out=""
        for (i++; i <= length(data); i++) {
            c=substr(data,i,1)
            if (c == "\"") return out
            if (c == "\\") {
                i++; escaped=substr(data,i,1)
                if (escaped == "\"" || escaped == "\\" || escaped == "/") c=escaped
                else if (escaped == "u") { i+=4; c="?" }
                else c="?"
            }
            out=out c
        }
        invalid=1
        return ""
    }
    { data=data $0 "\n" }
    END {
        for (i=1; i<=length(data); i++) {
            c=substr(data,i,1)
            if (c == "\"") {
                value=string()
                j=i+1
                while (substr(data,j,1) ~ /[[:space:]]/) j++
                if (substr(data,j,1) != ":") continue
                if (!inside && depth == 1 && arrays == 0 && value == "assets") want=1
                if (inside && depth == 2 && arrays == 1 && (value == "name" || value == "digest" || value == "browser_download_url")) {
                    key=value; j++
                    while (substr(data,j,1) ~ /[[:space:]]/) j++
                    if (substr(data,j,1) == "\"") {
                        i=j; value=string()
                        if (key == "name") name=value
                        else if (key == "digest") digest=value
                        else url=value
                    }
                }
            } else if (c == "[") {
                if (want && depth == 1 && arrays == 0) { inside=1; want=0 }
                arrays++
            } else if (c == "]") {
                arrays--
                if (inside && arrays == 0) inside=0
            } else if (c == "{") {
                depth++
                if (inside && depth == 2 && arrays == 1) { name=""; digest=""; url="" }
            } else if (c == "}") {
                if (inside && depth == 2 && arrays == 1 && substr(name,1,5) == "xcmd-" && substr(name,1,12) != "xcmd-plugin-" && substr(name,length(name)-length(suffix)+1) == suffix) {
                    if (substr(digest,1,7) == "sha256:") digest=substr(digest,8)
                    else digest=""
                    print name; print digest; print url; found++
                }
                depth--
            }
        }
        if (found != 1 || invalid || depth != 0 || arrays != 0) exit 1
    }
' "$tmp/release.json" > "$tmp/asset" || { echo "No unique $target asset found in the $channel release" >&2; exit 1; }
name=$(sed -n '1p' "$tmp/asset")
digest=$(sed -n '2p' "$tmp/asset")
url=$(sed -n '3p' "$tmp/asset")
case "$name" in *[!A-Za-z0-9._+-]*) echo "Invalid asset name" >&2; exit 1 ;; esac
case "$digest" in *[!0123456789abcdef]*|'') echo "Missing or invalid SHA-256 digest" >&2; exit 1 ;; esac
[ "${#digest}" -eq 64 ] || { echo "Invalid SHA-256 digest" >&2; exit 1; }
case "$url" in https://github.com/xcmd-io/xcmd/releases/download/*/"$name") ;; *) echo "Invalid asset URL" >&2; exit 1 ;; esac
curl -fsSL --connect-timeout 15 --max-time 600 "$url" > "$tmp/package"
[ "$(checksum "$tmp/package")" = "$digest" ] || { echo "Downloaded package checksum does not match" >&2; exit 1; }

root=${name%.tar.gz}
tar -tzf "$tmp/package" > "$tmp/entries"
awk -v root="$root" '
    {
        path=$0
        if (path == root || path == root "/") next
        if (index(path, root "/") != 1 || path ~ /\\/ || path ~ /(^|\/)\.\.?($|\/)/ || seen[path]++) exit 1
        if (path == root "/.xcmd-release") exit 1
    }
' "$tmp/entries" || { echo "Package contains an unsafe or duplicate path" >&2; exit 1; }
tar -tvzf "$tmp/package" > "$tmp/types"
awk 'substr($1,1,1) != "-" && substr($1,1,1) != "d" { exit 1 }' "$tmp/types" || {
    echo "Package contains links or special files" >&2; exit 1;
}
mkdir "$tmp/unpacked"
tar -xzf "$tmp/package" -C "$tmp/unpacked"
[ -d "$tmp/unpacked/$root" ] || { echo "Package root is missing" >&2; exit 1; }
mkdir -p "$install_dir"
stage=$(mktemp -d "$install_dir/.xcmd-install.XXXXXXXX")
mkdir "$stage/payload" "$stage/backup"
cp -R "$tmp/unpacked/$root/." "$stage/payload/"
printf '%s\n%s\n' "$channel" "$name" > "$stage/payload/.xcmd-release"
(cd "$stage/payload" && find . -type d -print) > "$tmp/directories"
(cd "$stage/payload" && find . -type f ! -path './.xcmd-release' -print) > "$tmp/files"
while IFS= read -r entry; do
    file=${entry#./}
    printf '%s sha256:%s\n' "$file" "$(checksum "$stage/payload/$file")" >> "$stage/payload/.xcmd-release"
done < "$tmp/files"
printf './.xcmd-release\n' >> "$tmp/files"
# Plugins that earlier releases put next to xcmd come as packages now (and
# Local files is built in): copies the old marker lists as unchanged go.
: > "$tmp/removed"
if [ -f "$install_dir/.xcmd-release" ]; then
    sed -n '3,$p' "$install_dir/.xcmd-release" > "$tmp/old-marker"
    while IFS= read -r line; do
        file=${line%% sha256:*}
        hash=${line#* sha256:}
        case "$file" in xcmd-plugin-*) ;; *) continue ;; esac
        case "$file" in */*|*[!A-Za-z0-9._-]*) continue ;; esac
        if [ -e "$stage/payload/$file" ] || [ -L "$install_dir/$file" ] || [ ! -f "$install_dir/$file" ]; then
            continue
        fi
        if [ "$(checksum "$install_dir/$file")" = "$hash" ]; then
            printf '%s\n' "$file" >> "$tmp/removed"
        fi
    done < "$tmp/old-marker"
fi
echo "Installing package contents to $install_dir"
echo "Existing files with the same names will be replaced."
committing=1
while IFS= read -r entry; do
    [ "$entry" != . ] || continue
    dir=${entry#./}
    if [ -L "$install_dir/$dir" ] || { [ -e "$install_dir/$dir" ] && [ ! -d "$install_dir/$dir" ]; }; then
        echo "Cannot install into $install_dir/$dir" >&2
        exit 1
    fi
    [ -d "$install_dir/$dir" ] || mkdir "$install_dir/$dir"
    mkdir -p "$stage/backup/$dir"
done < "$tmp/directories"
while IFS= read -r entry; do
    file=${entry#./}
    if [ -d "$install_dir/$file" ] && [ ! -L "$install_dir/$file" ]; then
        echo "Cannot replace directory $install_dir/$file" >&2
        exit 1
    fi
    if [ -e "$install_dir/$file" ] || [ -L "$install_dir/$file" ]; then
        mv "$install_dir/$file" "$stage/backup/$file"
        printf '%s\n' "$file" >> "$tmp/backed-up"
    fi
    mv "$stage/payload/$file" "$install_dir/$file"
    printf '%s\n' "$file" >> "$tmp/installed"
done < "$tmp/files"
while IFS= read -r file; do
    mv "$install_dir/$file" "$stage/backup/$file"
    printf '%s\n' "$file" >> "$tmp/backed-up"
    echo "Removed $file: plugins now install as packages."
done < "$tmp/removed"
committing=0
echo "Installed $name. Run $install_dir/xcmd"
case ":$PATH:" in *":$install_dir:"*) ;; *) echo "Add $install_dir to PATH to run xcmd by name." ;; esac

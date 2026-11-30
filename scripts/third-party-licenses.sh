#!/usr/bin/env bash
# Writes the third-party license notices shipped in release packages.
# Usage: scripts/third-party-licenses.sh <target-triple> <output-file>
# Needs cargo-about (cargo install cargo-about --locked --features cli) and curl.
set -euo pipefail

if [[ $# -ne 2 ]]; then
    echo "Usage: $0 <target-triple> <output-file>" >&2
    exit 2
fi
target="$1"
output="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
cd "$(dirname "$0")/.."

cargo about generate --workspace --locked --fail --target "$target" -o "$output" about.hbs

# irosashi embeds TextMate grammars and themes from shikijs/textmate-grammars-themes;
# append their notices at the commit irosashi pins in its provenance lock.
manifest="$(cargo metadata --format-version 1 --locked \
    | grep -o '"manifest_path":"[^"]*irosashi-[^"]*Cargo.toml"' \
    | head -n 1 | sed -e 's/^"manifest_path":"//' -e 's/"$//' -e 's/\\\\/\//g')"
if [[ -z "$manifest" ]]; then
    echo "irosashi is not a dependency; drop its notices from $0" >&2
    exit 1
fi
provenance="$(dirname "$manifest")/assets/provenance.lock.json"
commit="$(sed -n '/"grammars-themes"/,/}/s/.*"commit": *"\([0-9a-f]\{40\}\)".*/\1/p' "$provenance")"
if [[ -z "$commit" ]]; then
    echo "Cannot find the grammars-themes commit in $provenance" >&2
    exit 1
fi
for package in tm-grammars tm-themes; do
    url="https://raw.githubusercontent.com/shikijs/textmate-grammars-themes/$commit/packages/$package/NOTICE"
    {
        printf '\n================================================================================\n'
        printf 'TextMate %s embedded by irosashi\n' "${package#tm-}"
        printf 'From %s\n' "$url"
        printf -- '--------------------------------------------------------------------------------\n\n'
        curl --fail --silent --show-error --location --retry 3 "$url"
    } >> "$output"
done

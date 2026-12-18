#!/bin/sh
# Writes the signed OTA manifest for a firmware image.
#
#   tools/sign-release.sh <firmware.bin> <version> <private-key.pem> > snowmeter.manifest
#
# The device downloads the manifest, checks the signature with the public key compiled into
# it (ota-public-key.txt), and only then downloads the image and compares its SHA-256.
# The signed message is (each line ends with \n):
#
#   snowmeter-ota-v1
#   <version>
#   <size in bytes>
#   <sha256 of the image, lowercase hex>
#
# Keep it in sync with `Manifest::signed_message` in snowmeter-core/src/ota.rs.
set -eu

bin=$1
version=$2
key=$3
repo=$(cd "$(dirname "$0")/.." && pwd)

case $version in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *) echo "version must look like 1.2.3, got '$version'" >&2; exit 1 ;;
esac

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

size=$(wc -c < "$bin" | tr -d ' ')
sha=$(sha256sum "$bin" | cut -d' ' -f1)
printf 'snowmeter-ota-v1\n%s\n%s\n%s\n' "$version" "$size" "$sha" > "$tmp/message"
openssl pkeyutl -sign -inkey "$key" -rawin -in "$tmp/message" -out "$tmp/sig"

# Check the signature against the committed public key, so a wrong secret fails the release
# instead of producing updates that every device rejects.
{ printf '\060\052\060\005\006\003\053\145\160\003\041\000'; xxd -r -p "$repo/ota-public-key.txt"; } > "$tmp/pub.der"
openssl pkey -pubin -inform DER -in "$tmp/pub.der" -out "$tmp/pub.pem"
if ! openssl pkeyutl -verify -pubin -inkey "$tmp/pub.pem" -rawin -in "$tmp/message" -sigfile "$tmp/sig" > /dev/null; then
    echo "signature does not match ota-public-key.txt: wrong signing key?" >&2
    exit 1
fi

printf 'format=1\nversion=%s\nsize=%s\nsha256=%s\nsignature=%s\n' \
    "$version" "$size" "$sha" "$(od -An -tx1 "$tmp/sig" | tr -d ' \n')"

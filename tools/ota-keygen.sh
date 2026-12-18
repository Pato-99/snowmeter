#!/bin/sh
# Generates the Ed25519 key pair that signs firmware releases.
#
#   tools/ota-keygen.sh [private-key-file]
#
# The private key (default: ~/.config/snowmeter/ota-signing-key.pem) never goes into the
# repository: put its content into the GitHub secret OTA_SIGNING_KEY. The public key is
# written to ota-public-key.txt (hex), which is committed and compiled into the firmware.
# A new key pair only takes effect on devices after they run firmware built with it, so
# keep the private key safe: losing it means flashing every device over USB again.
set -eu

key=${1:-"$HOME/.config/snowmeter/ota-signing-key.pem"}
repo=$(cd "$(dirname "$0")/.." && pwd)

if [ -e "$key" ]; then
    echo "$key already exists; refusing to overwrite it" >&2
    exit 1
fi
mkdir -p "$(dirname "$key")"
umask 077
openssl genpkey -algorithm ed25519 -out "$key"
# The DER public key is a 12-byte header followed by the 32-byte key.
openssl pkey -in "$key" -pubout -outform DER | tail -c 32 | od -An -tx1 | tr -d ' \n' > "$repo/ota-public-key.txt"
echo >> "$repo/ota-public-key.txt"

echo "private key: $key   (add its content as the GitHub secret OTA_SIGNING_KEY)"
echo "public key:  $repo/ota-public-key.txt"

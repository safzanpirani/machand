#!/bin/sh
# Install or update MacHand on this Mac: sh scripts/install.sh path/to/machand
# The app is signed with a certificate made once on this Mac. macOS ties the two permissions to
# that signature, so an update keeps them.
set -eu
bin=${1:?usage: install.sh path/to/machand}
app="$HOME/Applications/MacHand.app"
support="$HOME/Library/Application Support/MacHand"
keys="$support/signing"
keychain="$keys/signing.keychain-db"
label=dev.safzan.machand
plist="$HOME/Library/LaunchAgents/$label.plist"

mkdir -p "$HOME/Applications" "$HOME/.local/bin" "$HOME/Library/LaunchAgents"
mkdir -p -m 700 "$support" "$keys"
chmod 700 "$support" "$keys"

if [ ! -f "$keychain" ]; then
  umask 077
  trap 'rm -f "$keys/key.pem" "$keys/id.p12" "$keys/cert.cnf"' EXIT
  openssl rand -hex 24 > "$keys/password"
  cat > "$keys/cert.cnf" <<'CNF'
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = MacHand Local Signing
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
CNF
  # The system openssl writes a p12 that the keychain can read.
  /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 7300 -config "$keys/cert.cnf" \
    -keyout "$keys/key.pem" -out "$keys/cert.pem" 2>/dev/null
  /usr/bin/openssl pkcs12 -export -inkey "$keys/key.pem" -in "$keys/cert.pem" \
    -out "$keys/id.p12" -passout "file:$keys/password"
  security create-keychain -p "$(cat "$keys/password")" "$keychain"
  security set-keychain-settings "$keychain"
  security unlock-keychain -p "$(cat "$keys/password")" "$keychain"
  security import "$keys/id.p12" -k "$keychain" -P "$(cat "$keys/password")" -T /usr/bin/codesign >/dev/null
  security set-key-partition-list -S apple-tool:,apple: -s -k "$(cat "$keys/password")" "$keychain" >/dev/null
  rm -f "$keys/key.pem" "$keys/id.p12" "$keys/cert.cnf"
  trap - EXIT
fi
security unlock-keychain -p "$(cat "$keys/password")" "$keychain"
identity=$(security find-identity -p codesigning "$keychain" | sed -n 's/^ *1) \([0-9A-F]\{40\}\).*/\1/p' | head -n 1)
[ -n "$identity" ] || { echo "install: no signing identity in $keychain" >&2; exit 1; }

new="$app.new"
rm -rf "$new"
mkdir -p "$new/Contents/MacOS"
cp "$bin" "$new/Contents/MacOS/machand"
chmod 755 "$new/Contents/MacOS/machand"
version=$("$bin" version | cut -d' ' -f2)
cat > "$new/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>$label</string>
<key>CFBundleName</key><string>MacHand</string>
<key>CFBundleExecutable</key><string>machand</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$version</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>LSUIElement</key><true/>
</dict></plist>
PLIST
# codesign finds the identity only in a keychain that is on the search list, so ours is on it meanwhile.
saved=$(security list-keychains -d user)
restore() { printf '%s\n' "$saved" | xargs security list-keychains -d user -s; }
trap restore EXIT
printf '%s\n' "$saved" | xargs security list-keychains -d user -s "$keychain"
codesign --force --sign "$identity" --keychain "$keychain" --identifier "$label" "$new"
restore
trap - EXIT
codesign --verify --strict "$new"

cat > "$plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>$label</string>
<key>ProgramArguments</key><array><string>$app/Contents/MacOS/machand</string><string>serve</string></array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><true/>
<key>LimitLoadToSessionType</key><string>Aqua</string>
<key>ProcessType</key><string>Interactive</string>
<key>StandardErrorPath</key><string>$support/daemon.log</string>
</dict></plist>
PLIST

domain="gui/$(id -u)"
launchctl bootout "$domain/$label" 2>/dev/null || true
rm -rf "$app"
mv "$new" "$app"
ln -sf "$app/Contents/MacOS/machand" "$HOME/.local/bin/machand"
# bootout returns before the old job is fully gone.
n=0
until launchctl bootstrap "$domain" "$plist" 2>/dev/null; do
  n=$((n + 1))
  [ "$n" -lt 20 ] || { echo "install: launchd refused $plist" >&2; exit 1; }
  sleep 0.5
done
n=0
until "$HOME/.local/bin/machand" call --op '{"method":"ping"}' >/dev/null 2>&1; do
  n=$((n + 1))
  [ "$n" -lt 20 ] || { echo "install: the daemon does not answer; see $support/daemon.log" >&2; exit 1; }
  sleep 0.5
done
echo "machand $version is running"
"$HOME/.local/bin/machand" permissions

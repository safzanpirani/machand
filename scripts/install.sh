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

unlock() { security unlock-keychain -p "$(cat "$keys/password")" "$keychain"; }
find_identity() {
  list=$(security find-identity -p codesigning "$keychain") || return
  printf '%s\n' "$list" | sed -n 's/^ *1) \([0-9A-F]\{40\}\).*/\1/p' | head -n 1
}
identity=
# key.pem goes last, so it is still there after a first run that was cut off in the middle.
if [ -f "$keychain" ] && [ ! -f "$keys/key.pem" ]; then
  unlock
  identity=$(find_identity)
fi
if [ -z "$identity" ]; then
  umask 077
  # A keychain that is only half made would stop every later run.
  undo() {
    security delete-keychain "$keychain" 2>/dev/null || true
    rm -f "$keychain" "$keys/id.p12" "$keys/cert.cnf" "$keys/key.pem"
  }
  undo
  trap undo EXIT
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
  unlock
  security import "$keys/id.p12" -k "$keychain" -P "$(cat "$keys/password")" -T /usr/bin/codesign >/dev/null
  security set-key-partition-list -S apple-tool:,apple: -s -k "$(cat "$keys/password")" "$keychain" >/dev/null
  identity=$(find_identity)
  [ -n "$identity" ] || { echo "install: no signing identity in $keychain" >&2; exit 1; }
  rm -f "$keys/id.p12" "$keys/cert.cnf" "$keys/key.pem"
  trap - EXIT
fi

new="$app.new"
rm -rf "$new"
mkdir -p "$new/Contents/MacOS"
cp "$bin" "$new/Contents/MacOS/machand"
chmod 755 "$new/Contents/MacOS/machand"
# Without a pipe, which would hide that the file does not run here.
version=$("$new/Contents/MacOS/machand" version) || {
  echo "install: $bin does not run on this Mac; nothing was installed" >&2
  rm -rf "$new"
  exit 1
}
version=${version#* }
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
start() {
  # bootout returns before the old job is fully gone.
  n=0
  until launchctl bootstrap "$domain" "$plist" 2>/dev/null; do
    n=$((n + 1))
    [ "$n" -lt 20 ] || { echo "install: launchd refused $plist" >&2; return 1; }
    sleep 0.5
  done
  n=0
  until "$HOME/.local/bin/machand" call --op '{"method":"ping"}' >/dev/null 2>&1; do
    n=$((n + 1))
    [ "$n" -lt 20 ] || { echo "install: the daemon does not answer; see $support/daemon.log" >&2; return 1; }
    sleep 0.5
  done
}
# The old app stays beside the new one until that one answers.
old="$app.old"
put_back() {
  [ -d "$old" ] || return 0
  launchctl bootout "$domain/$label" 2>/dev/null || true
  rm -rf "$app"
  mv "$old" "$app"
  if start; then echo "install: the old version is running again" >&2; fi
}
[ ! -d "$app" ] || rm -rf "$old"
trap put_back EXIT
[ ! -d "$app" ] || mv "$app" "$old"
mv "$new" "$app"
ln -sf "$app/Contents/MacOS/machand" "$HOME/.local/bin/machand"
launchctl bootout "$domain/$label" 2>/dev/null || true
start
trap - EXIT
rm -rf "$old"
echo "machand $version is running"
"$HOME/.local/bin/machand" permissions

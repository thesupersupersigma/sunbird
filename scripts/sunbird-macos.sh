#!/bin/sh
# Installs Sunbird for Desktop Phoenix on macOS: a Sunbird app in
# /Applications (~/Applications for accounts that can't write there) that starts a re-signed copy of Discord Phoenix with the
# loader inserted. Discord's own app stays untouched, so its updates never undo
# Sunbird, and the copy is rebuilt whenever Discord changes.
#
#   curl -fsSL https://assets.sunbird.tools/plugins/sunbird-macos.sh | sh
#   curl -fsSL https://assets.sunbird.tools/plugins/sunbird-macos.sh | sh -s -- "/path/to/Discord Phoenix.app"
#   curl -fsSL https://assets.sunbird.tools/plugins/sunbird-macos.sh | sh -s -- --uninstall
#
# The launcher runs a newer copy of this with --launcher-only, which rewrites
# Sunbird.app where it is and keeps the loader it has.
#
# SUNBIRD_SITE points it at a local server for testing.
#
# Phoenix is signed with the hardened runtime, which ignores
# DYLD_INSERT_LIBRARIES and refuses libraries Discord did not sign. The copy is
# signed ad hoc without it. Its restricted entitlements (keychain and app
# groups) can't come along, so the copy may ask you to log in once.
set -eu

site=${SUNBIRD_SITE:-https://assets.sunbird.tools}
home="$HOME/Library/Application Support/Sunbird"
launcher_only=
if [ "${1:-}" = --launcher-only ]; then
   launcher_only=1
   shift
fi
# /Applications is writable by admin accounts only. A refresh keeps Sunbird.app
# where it is.
if [ -n "$launcher_only" ] && [ -d /Applications/Sunbird.app ]; then
   app=/Applications/Sunbird.app
elif [ -n "$launcher_only" ] && [ -d "$HOME/Applications/Sunbird.app" ]; then
   app="$HOME/Applications/Sunbird.app"
elif [ -w /Applications ]; then
   app=/Applications/Sunbird.app
else
   app="$HOME/Applications/Sunbird.app"
fi
bundle_id=com.discord.DesktopGpui

if [ "${1:-}" = --uninstall ]; then
   # The login item Sunbird's settings add (`crates/ui-desktop/src/macos.rs`).
   rm -rf "$home" /Applications/Sunbird.app "$HOME/Applications/Sunbird.app" \
      "$HOME/Library/LaunchAgents/tools.sunbird.launcher.plist"
   echo "Sunbird is uninstalled. Discord itself was not changed."
   exit 0
fi

if [ "$(uname -s)" != Darwin ]; then
   echo "This installer is for macOS." >&2
   exit 1
fi

# What the site serves is loaded into Discord, so only https, or plain http to
# this machine for testing.
case $site in
   https://*) proto==https ;;
   http://127.0.0.1 | http://127.0.0.1[:/]* | http://localhost | http://localhost[:/]*) proto==http ;;
   *)
      echo "SUNBIRD_SITE must be https:// or a localhost server, not $site" >&2
      exit 1
      ;;
esac

# DYLD_INSERT_LIBRARIES splits on colons, and the launcher quotes the rest.
case $home in
   *[:\"\$\`\\\']*)
      echo "Sunbird can't be installed under $home: it has a colon or quote." >&2
      exit 1
      ;;
esac

is_phoenix() {
   [ -f "$1/Contents/Info.plist" ] &&
      [ "$(/usr/bin/plutil -extract CFBundleIdentifier raw "$1/Contents/Info.plist" 2>/dev/null)" = $bundle_id ]
}

script="curl -fsSL $site/plugins/sunbird-macos.sh | sh -s --"
discord=${1:-}
if [ -n "$discord" ] && ! is_phoenix "$discord"; then
   echo "$discord is not Discord Phoenix. Pass the path of Discord Phoenix's app:" >&2
   echo "  $script \"/Applications/Discord Phoenix.app\"" >&2
   exit 1
fi
if [ -z "$discord" ]; then
   for candidate in "/Applications/Discord Phoenix.app" "$HOME/Applications/Discord Phoenix.app"; do
      if is_phoenix "$candidate"; then
         discord=$candidate
         break
      fi
   done
fi
if [ -z "$discord" ]; then
   # Spotlight finds it wherever it was moved or renamed.
   discord=$(/usr/bin/mdfind "kMDItemCFBundleIdentifier == '$bundle_id'" 2>/dev/null |
      while read -r found; do
         # Not Sunbird's own copy.
         [ "${found#"$home"/}" = "$found" ] || continue
         if is_phoenix "$found"; then
            echo "$found"
            break
         fi
      done)
fi
if [ -z "$discord" ]; then
   cat >&2 <<EOF
Couldn't find Discord Phoenix in /Applications, ~/Applications or Spotlight.

Install Discord Phoenix, then run this again, with its path if it lives
somewhere else:
  $script "/path/to/Discord Phoenix.app"
EOF
   exit 1
fi
discord=$(cd "$discord" && pwd -P)
echo "Using Discord Phoenix at $discord"

# Single-quotes a value for the generated launcher.
q() { printf "'%s'" "$(printf %s "$1" | sed "s/'/'\\\\''/g")"; }

# An earlier install may have used the other folder.
for other in /Applications/Sunbird.app "$HOME/Applications/Sunbird.app"; do
   [ -n "$launcher_only" ] || [ "$other" = "$app" ] || rm -rf "$other"
done
mkdir -p "$home" "$app/Contents/MacOS" "$app/Contents/Resources"

# The launcher brings the loader up to the site's version and the copy up to
# Discord's before each start, and keeps what it has when offline. Each run
# downloads and copies to its own name, so two starts at once never use a
# half-written file. It is written beside and renamed into place, since a
# running launcher may be what rewrites it.
cat >"$app/Contents/MacOS/sunbird.new" <<EOF
#!/bin/sh
home=$(q "$home")
site=$(q "$site")
discord=$(q "$discord")
app=$(q "$app")
copy="\$home/Sunbird.app"
# Intel Macs, and Apple silicon running Discord's Intel build under Rosetta,
# load the x86_64 loader.
arch=arm64
case \$(/usr/bin/file -b "\$discord/Contents/MacOS/Discord" 2>/dev/null) in
   *arm64*) ;;
   *x86_64*) arch=x86_64 ;;
esac
[ "\$(/usr/bin/uname -m)" = x86_64 ] && arch=x86_64
loader_fits() { /usr/bin/file -b "\$home/libphoenix.dylib" 2>/dev/null | grep -q "\$arch"; }
# Bumped when the copy's branding changes, so existing copies are rebuilt.
brand=4
fetch() { /usr/bin/curl -fsSL --proto $proto --proto-redir =https "\$@" 2>/dev/null; }
# CRC-32 as version.json lists it: gzip's trailer holds it, little-endian.
crc32() { gzip -c <"\$1" | tail -c8 | od -An -N4 -tu4 | tr -d ' \\n'; }
fail() {
   /usr/bin/osascript -e 'on run argv' -e 'display alert "Sunbird" message (item 1 of argv)' \\
      -e 'end run' -- "\$1" >/dev/null 2>&1
   echo "\$1" >&2
   exit 1
}

# Sunbird's settings write this into the runtime's home; a loader that is
# already here is kept when they turn updates off. --update always checks.
conf="\${LIBDISCORD_DATA_DIR:-\$HOME/Library/Application Support/libdiscord}/sunbird/launcher.conf"
manifest= version=
if [ "\${1:-}" = --update ] || ! loader_fits ||
   ! grep -qx 'auto_update=false' "\$conf" 2>/dev/null; then
   manifest=\$(fetch --max-time 5 "\$site/version.json")
   version=\$(printf '%s\\n' "\$manifest" | sed -n 's/.*"loader": *"\([^"]*\)".*/\1/p')
fi
# A changed installer on the site rewrites this launcher, and the new one
# carries on with this start. Any failure keeps this one.
crc=\$(printf '%s\\n' "\$manifest" | sed -n 's/.*"sunbird-macos.sh": *\([0-9]*\).*/\1/p')
if [ -n "\$crc" ] && [ "\${1:-}" != --update ] && [ -z "\${SUNBIRD_SELF_UPDATED:-}" ] &&
   ! grep -qx 'auto_update=false' "\$conf" 2>/dev/null &&
   [ -w "\$app/Contents" ] && [ -w "\$app/Contents/MacOS" ] &&
   [ "\$crc" != "\$(cat "\$home/installer.crc" 2>/dev/null)" ]; then
   tmp=\$(mktemp "\$home/installer.XXXXXX")
   if fetch --max-time 30 -o "\$tmp" "\$site/plugins/sunbird-macos.sh" &&
      [ "\$(head -c 9 "\$tmp")" = '#!/bin/sh' ] && [ "\$(crc32 "\$tmp")" = "\$crc" ] &&
      SUNBIRD_SITE=\$site sh "\$tmp" --launcher-only "\$discord" >/dev/null 2>&1; then
      rm -f "\$tmp"
      exec env SUNBIRD_SELF_UPDATED=1 "\$app/Contents/MacOS/sunbird" "\$@"
   fi
   rm -f "\$tmp"
fi
unset SUNBIRD_SELF_UPDATED
if [ -n "\$version" ] && { ! loader_fits || [ "\$version" != "\$(cat "\$home/version" 2>/dev/null)" ]; }; then
   # dyld refuses to start Discord when the inserted library isn't one, so a
   # captive portal's page must never replace it.
   want=\$(printf '%s\\n' "\$manifest" | sed -n 's/.*"libphoenix-macos-\$arch.dylib": *\([0-9]*\).*/\1/p')
   tmp=\$(mktemp "\$home/libphoenix.dylib.XXXXXX")
   if fetch --max-time 60 -o "\$tmp" "\$site/plugins/libphoenix-macos-\$arch.dylib" &&
      [ -n "\$want" ] && [ "\$(crc32 "\$tmp")" = "\$want" ]; then
      mv "\$tmp" "\$home/libphoenix.dylib"
      echo "\$version" >"\$home/version"
   else
      rm -f "\$tmp"
   fi
fi
[ "\${1:-}" = --update ] && exit 0
[ -d "\$discord" ] || fail "Discord Phoenix is gone from \$discord. Run the Sunbird installer again."

# Rebuilt when Discord's executable changed, or when the copy lost its ad hoc
# signature, which Discord's updater would put back. An update the updater
# installed into the copy is newer than Discord Phoenix, so it is kept.
bundle_version() { /usr/bin/plutil -extract CFBundleVersion raw "\$1/Contents/Info.plist" 2>/dev/null; }
version_gt() {
   [ -n "\$1" ] && [ -n "\$2" ] && /usr/bin/awk -v a="\$1" -v b="\$2" 'BEGIN {
      na = split(a, pa, "."); nb = split(b, pb, ".");
      n = (na > nb) ? na : nb;
      for (i = 1; i <= n; i++) {
         va = pa[i] + 0; vb = pb[i] + 0;
         if (va != vb) exit (va > vb) ? 0 : 1;
      }
      exit 1;
   }'
}
needs_rebuild() {
   [ "\$stamp" != "\$(cat "\$home/stamp" 2>/dev/null)" ] ||
      ! /usr/bin/codesign -dv "\$copy" 2>&1 | grep -q 'Signature=adhoc'
}
stamp="\$(/usr/bin/stat -f '%m %z' "\$discord/Contents/MacOS/Discord") brand \$brand"
if needs_rebuild; then
   lock="\$home/rebuild.lock"
   locked=
   for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
      if mkdir "\$lock" 2>/dev/null; then
         locked=1
         trap 'rm -rf "\$lock"' EXIT INT TERM
         break
      fi
      # A launcher killed mid-rebuild never removes its lock.
      if [ -n "\$(/usr/bin/find "\$lock" -maxdepth 0 -mmin +5 2>/dev/null)" ]; then
         rm -rf "\$lock"
         continue
      fi
      sleep 0.5
   done
   if [ -n "\$locked" ] && needs_rebuild; then
      source=\$discord
      if [ -d "\$copy" ] && version_gt "\$(bundle_version "\$copy")" "\$(bundle_version "\$discord")"; then
         source=\$copy
      fi
      tmp=\$(mktemp -d "\$home/Sunbird.XXXXXX")
      new="\$tmp/Sunbird.app"
      # A clone on APFS, so the copy takes no space until Discord updates.
      if ! /bin/cp -cR "\$source" "\$new" 2>/dev/null; then
         rm -rf "\$new"
         /usr/bin/ditto "\$source" "\$new" || { rm -rf "\$tmp"; fail "Couldn't copy Discord Phoenix."; }
      fi
      /usr/bin/xattr -cr "\$new"
      # Named and drawn as Sunbird in the Dock, the app switcher and the menu
      # bar. The bundle id stays Discord's, which its data and login go by. The
      # asset catalog's icon outranks CFBundleIconFile, so its name goes.
      plist="\$new/Contents/Info.plist"
      /usr/bin/plutil -replace CFBundleName -string Sunbird "\$plist" &&
         /usr/bin/plutil -replace CFBundleDisplayName -string Sunbird "\$plist" &&
         { /usr/bin/plutil -extract LSEnvironment xml1 -o - "\$plist" >/dev/null 2>&1 ||
            /usr/bin/plutil -insert LSEnvironment -xml '<dict/>' "\$plist"; } &&
         /usr/bin/plutil -replace LSEnvironment.DYLD_INSERT_LIBRARIES -string "\$home/libphoenix.dylib" "\$plist" &&
         /usr/bin/plutil -replace LSEnvironment.SUNBIRD -string $(q "$app") "\$plist" ||
         { rm -rf "\$tmp"; fail "Couldn't configure Sunbird's Info.plist."; }
      if [ -f "\$home/Sunbird.icns" ]; then
         cp "\$home/Sunbird.icns" "\$new/Contents/Resources/Sunbird.icns"
         /usr/bin/plutil -remove CFBundleIconName "\$plist" 2>/dev/null || true
         /usr/bin/plutil -replace CFBundleIconFile -string Sunbird "\$plist"
      fi
      # Ad hoc, without the hardened runtime or Discord's entitlements; the
      # helpers and frameworks inside keep Discord's own signatures.
      if ! /usr/bin/codesign --force --sign - "\$new" >/dev/null 2>&1; then
         rm -rf "\$tmp"
         fail "Couldn't sign the copy of Discord Phoenix."
      fi
      rm -rf "\$copy" "\$home/Discord.app"
      mv "\$new" "\$copy"
      rmdir "\$tmp"
      echo "\$stamp" >"\$home/stamp"
      # The Dock and Finder cache icons by path until told the bundle changed.
      /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "\$copy" 2>/dev/null || true
   fi
   if [ -n "\$locked" ]; then
      rm -rf "\$lock"
      trap - EXIT INT TERM
   fi
fi

[ -f "\$home/libphoenix.dylib" ] ||
   fail "Sunbird hasn't been downloaded yet. Check your connection and open Sunbird again."

# A second Discord hands off to the running one and exits, so one running
# without Sunbird, Discord Phoenix itself or the copy, is quit first. One that
# has Sunbird is brought forward by open.
pids= sunbird=
for pid in \$(/bin/ps -axo pid=,comm= | /usr/bin/awk \
   -v phoenix="\$discord/Contents/MacOS/Discord" -v copy="\$copy/Contents/MacOS/Discord" \
   '{ pid = \$1; sub(/^ *[0-9]+ /, ""); if (\$0 == phoenix || \$0 == copy) print pid }'); do
   pids="\$pids \$pid"
   /usr/sbin/lsof -p "\$pid" 2>/dev/null | grep -q libphoenix && sunbird=1
done
if [ -n "\$pids" ] && [ -z "\$sunbird" ]; then
   kill \$pids 2>/dev/null
   for _ in 1 2 3 4 5 6 7 8 9 10; do
      alive=
      for pid in \$pids; do kill -0 "\$pid" 2>/dev/null && alive=1; done
      [ -z "\$alive" ] && break
      sleep 0.5
   done
fi
exec /usr/bin/open -a "\$copy" --args "\$@"
EOF
chmod +x "$app/Contents/MacOS/sunbird.new"
mv -f "$app/Contents/MacOS/sunbird.new" "$app/Contents/MacOS/sunbird"
# The launcher compares this with the site's installer to know when to
# replace itself. A piped install has no file to hash, so its first start
# fetches the installer once.
if [ "${0#*/}" != "$0" ] && [ -f "$0" ]; then
   gzip -c <"$0" | tail -c8 | od -An -N4 -tu4 | tr -d ' \n' >"$home/installer.crc"
else
   rm -f "$home/installer.crc"
fi

# Sunbird's mark, the dashboard's sun, drawn with AppKit so no image ships.
make_icon() {
   work=$(mktemp -d)
   /usr/bin/osascript -l JavaScript - "$work/icon.png" >/dev/null 2>&1 <<'JS' || { rm -rf "$work"; return 1; }
function run(argv) {
   ObjC.import('AppKit');
   const size = 1024, center = size / 2, unit = (size / 32) * 0.86;
   const rep = $.NSBitmapImageRep.alloc.initWithBitmapDataPlanesPixelsWidePixelsHighBitsPerSampleSamplesPerPixelHasAlphaIsPlanarColorSpaceNameBytesPerRowBitsPerPixel(
      null, size, size, 8, 4, true, false, $.NSDeviceRGBColorSpace, 0, 0);
   $.NSGraphicsContext.saveGraphicsState;
   $.NSGraphicsContext.setCurrentContext($.NSGraphicsContext.graphicsContextWithBitmapImageRep(rep));
   [[14, 0x1e1f22], [12, 0xf59e0b], [5, 0xfff3b0]].forEach(([r, rgb]) => {
      $.NSColor.colorWithSRGBRedGreenBlueAlpha((rgb >> 16 & 255) / 255, (rgb >> 8 & 255) / 255, (rgb & 255) / 255, 1).setFill;
      $.NSBezierPath.bezierPathWithOvalInRect($.NSMakeRect(center - r * unit, center - r * unit, 2 * r * unit, 2 * r * unit)).fill;
   });
   $.NSGraphicsContext.restoreGraphicsState;
   rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $()).writeToFileAtomically(argv[0], true);
}
JS
   mkdir "$work/Sunbird.iconset"
   for size in 16 32 128 256 512; do
      /usr/bin/sips -z $size $size "$work/icon.png" --out "$work/Sunbird.iconset/icon_${size}x${size}.png" >/dev/null &&
         /usr/bin/sips -z $((size * 2)) $((size * 2)) "$work/icon.png" \
            --out "$work/Sunbird.iconset/icon_${size}x${size}@2x.png" >/dev/null || { rm -rf "$work"; return 1; }
   done
   /usr/bin/iconutil -c icns "$work/Sunbird.iconset" -o "$1"
   status=$?
   rm -rf "$work"
   return $status
}
# A refresh reuses the icon drawn at install.
if [ -n "$launcher_only" ] && [ -f "$home/Sunbird.icns" ]; then
   cp "$home/Sunbird.icns" "$app/Contents/Resources/Sunbird.icns"
elif make_icon "$home/Sunbird.icns"; then
   cp "$home/Sunbird.icns" "$app/Contents/Resources/Sunbird.icns"
else
   echo "Couldn't draw Sunbird's icon; it keeps a plain one." >&2
fi
cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
   <key>CFBundleExecutable</key><string>sunbird</string>
   <key>CFBundleIdentifier</key><string>tools.sunbird.launcher</string>
   <key>CFBundleName</key><string>Sunbird</string>
   <key>CFBundleDisplayName</key><string>Sunbird</string>
   <key>CFBundleIconFile</key><string>Sunbird</string>
   <key>CFBundlePackageType</key><string>APPL</string>
   <key>CFBundleShortVersionString</key><string>1.0</string>
   <key>LSMinimumSystemVersion</key><string>13.0</string>
   <key>LSUIElement</key><true/>
</dict>
</plist>
EOF
/usr/bin/codesign --force --sign - "$app" >/dev/null 2>&1 || true
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$app" 2>/dev/null || true

if [ -n "$launcher_only" ] && [ -f "$home/libphoenix.dylib" ]; then
   echo "Sunbird's launcher is refreshed."
   exit 0
fi
# First download now, so a missing network shows up here rather than as a
# Discord without Sunbird.
echo "Downloading Sunbird..."
rm -f "$home/version"
"$app/Contents/MacOS/sunbird" --update
if [ -f "$home/libphoenix.dylib" ]; then
   echo "Sunbird is installed at $app. Quit Discord, then open Sunbird from there or Spotlight."
else
   echo "Installed, but downloading Sunbird failed. It will retry each time you open it." >&2
fi
echo "It runs a copy of Discord Phoenix from $discord: if you move that app, run this again."

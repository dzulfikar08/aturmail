#!/usr/bin/env bash
# Rebrands an Overlook checkout as Aturmail.
#
# Aturmail is a fork of Overlook (https://github.com/last-refuge/overlook, MIT). To keep
# rebasing onto upstream cheap, feature and fix commits keep upstream's names, and the
# whole rebrand is one commit made by this script:
#
#   git rebase upstream/main            # drop the old "Rebrand to Aturmail" commit first
#   branding/aturmail/rebrand.sh
#   cargo test --workspace && git commit -am "Rebrand to Aturmail"
#
# The script is idempotent and fails loudly when an anchor it patches has moved upstream.
# Internal names stay as they are: crate names (overlook-*), log targets, the profile's
# overlook.sqlite, and the OVERLOOK_* environment variables.
set -euo pipefail
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"

BRAND=branding/aturmail
REPO=dzulfikar08/aturmail          # where Aturmail's releases (and the updater) would live
APP_ID=com.atur.aturmail

die() { echo "rebrand: $*" >&2; exit 1; }
[[ -f $BRAND/aturmail-app-icon.svg ]] || die "run from an Aturmail checkout ($BRAND missing)"

# --- 1. Packaging files take the new app id --------------------------------------------
for ext in desktop metainfo.xml yml; do
  if [[ -f packaging/ai.lastrefuge.Overlook.$ext ]]; then
    git mv -f "packaging/ai.lastrefuge.Overlook.$ext" "packaging/$APP_ID.$ext"
  fi
done

# --- 2. Text replacements ----------------------------------------------------------------
# Every tracked text file except vendored code, upstream's internal design/dev notes, brand
# sources, and the licence (handled below).
mapfile -t FILES < <(git ls-files -z | tr '\0' '\n' | grep -Ev \
  '^(vendor/|llm-docs/|branding/|\.impeccable/|docs/screenshots/|LICENSE$|README\.md$|Cargo\.lock$)' \
  | grep -Ev '\.(png|jpg|jpeg|gif|ico|icns|ttf|otf|woff2?|pdf|eml|sqlite|zip|gz)$')

perl -0pi -e '
  my $is_rs = $ARGV =~ /\.rs$/;
  my $is_pkg = $ARGV =~ m{^(packaging/|scripts/make-|Makefile$|install\.sh$|\.github/|crates/overlook-app/Info\.plist$)};

  # Identity: app id, directories, Message-ID domain.
  s/ai\.lastrefuge\.Overlook/com.atur.aturmail/g;
  s/ai\.Last-Refuge\.Overlook/com.Atur.Aturmail/g;
  s/ProjectDirs::from\("ai", "Last Refuge", "Overlook"\)/ProjectDirs::from("com", "Atur", "Aturmail")/g;
  s/\("ai", "Last Refuge", "Overlook"\)/("com", "Atur", "Aturmail")/g;
  s/overlook\.lastrefuge\.ai/aturmail.diatur.com/g;
  s{\.config/overlook\b}{.config/aturmail}g;

  # About: our own links, and credit to the app this is based on.
  s/setting_row\("Last Refuge", "", (Button::new\("about-site"\)[^\n]*?)label\("lastrefuge\.ai"\)([^\n]*?)"https:\/\/lastrefuge\.ai\/"/setting_row("Atur", "", ${1}label("diatur.com")${2}"https:\/\/diatur.com\/"/g;
  s/setting_row\("Source", "", (Button::new\("about-repo"\))/setting_row("Based on Overlook by Last Refuge (MIT)", "", $1/g;
  s/entry\(AB, "Links", "Source", "github\.com\/last-refuge\/overlook"/entry(AB, "Links", "Based on Overlook", "github.com\/last-refuge\/overlook"/g;

  # Packaging metadata.
  s/# Maintainer: Last Refuge <hello\@lastrefuge\.ai>/# Maintainer: Dzulfikar Ats Tsauri/g;
  s/<developer id="ai\.lastrefuge"><name>Last Refuge<\/name><\/developer>/<developer id="com.atur"><name>Atur<\/name><\/developer>/g;
  s{https://lastrefuge\.ai/}{https://diatur.com/}g;

  # GitHub Actions: CI on the aturmail default branch; releases built on GitHub runners
  # compile in the update channel (this repository) and the Google client from its secrets.
  s/^(    branches: )\[main\]$/$1\[aturmail\]/mg if $ARGV =~ m{^\.github/workflows/ci\.yml$};
  s/\boverlook-(?=ci-)/aturmail-/g if $is_pkg;
  s/# Releases carry Last Refuge.s Google-verified OAuth client,/# Releases carry the Google OAuth client from the repository secrets,/g;
  s/^(permissions:\n  contents: read\n)(?!env:)/${1}env:\n  ATURMAIL_UPDATE_REPO: \${{ github.repository }}\n/m if $ARGV =~ m{^\.github/workflows/release\.yml$};
  s/strip_prefix\("overlook "\)/strip_prefix("aturmail ")/g;

  # Releases and the updater point at Aturmail, except the credit lines above.
  s{^(.*(?:about-repo|"Based on Overlook").*)$}{ (my $x = $1) =~ s/last-refuge\/overlook/\x01KEEP\x01/g; $x }gme;
  s{last-refuge/overlook}{'"$REPO"'}g;
  s{\x01KEEP\x01}{last-refuge/overlook}g;

  # Taglines and endorsement.
  s/A clear view of what matters\. Thoughtfully made for Linux\./All your mail, in order. Made for Linux and macOS./g;
  s/Overlook: a clear view of what matters\. A native Linux mail client by Last Refuge\./Aturmail: all your mail, in order. A native mail client by Atur, based on Overlook by Last Refuge./g;
  s/[Aa] clear view of what matters\. A calmer place for your mail\./All your mail, in order./g;
  s/ — a clear view of what matters\./ — all your mail, in order./g;
  s/A calmer place for your mail\./All your mail, in order./g;
  s/· by Last Refuge/· by Atur/g;
  s/child\("by Last Refuge"\)/child("by Atur")/g;

  # Brand assets.
  s{branding/assets/overlook-(app-icon\.svg|icon-)}{branding/aturmail/aturmail-$1}g;
  s{branding/assets/overlook-symbolic\.svg}{branding/aturmail/aturmail-symbolic.svg}g;
  s{branding/assets/overlook-alpine-dawn\.png}{branding/aturmail/aturmail-welcome.png}g;
  s/\boverlook-(app-icon\.svg|icon-)/aturmail-$1/g;
  s/const UNREAD_SVG: &str = r#"<svg.*?<\/svg>"#;/const UNREAD_SVG: &str = include_str!("..\/..\/..\/branding\/aturmail\/aturmail-symbolic-unread.svg");/s;

  # Binary and user-visible lower-case names.
  s/(\[\[bin\]\]\nname = )"overlook"/$1"aturmail"/;
  s/"overlook"/"aturmail"/g if $is_rs;
  s{(bin/|release/|debug/|MacOS/|theme-set\.d/|command -v |Usage: |/tmp/)overlook\b}{$1aturmail}g;
  s/\boverlook(?= --)/aturmail/g;
  s/\boverlook(?= mcp\b)/aturmail/g;
  s/\boverlook(-launch-|-tray-icons)/aturmail$1/g;
  s/\boverlook\.log\b/aturmail.log/g;
  s/CARGO_BIN_EXE_overlook\b/CARGO_BIN_EXE_aturmail/g;
  s/"overlook \{\}"/"aturmail {}"/g;
  s{share/overlook\b}{share/aturmail}g;
  s/rustc-link-arg-bin=overlook=/rustc-link-arg-bin=aturmail=/g;
  s/\boverlook-(?=\$)/aturmail-/g if $is_pkg;
  s{"overlook/google-oauth-client\.json"}{"aturmail/google-oauth-client.json"}g;
  s/(?<![\w.\$-])(?<!crates\/)(?<!-p )overlook(?![\w-]|\.sqlite)/aturmail/g if $is_pkg;
  s/\bOverlook(?=\.(?:app|icns|iconset)\b)/Aturmail/g;

  # Product name in prose and strings: not identifiers (QuitOverlook, AccountMark::Overlook),
  # not the enum variant, and not the credit lines.
  s/(?<![\w:])Overlook(?![\w])(?! by Last Refuge)(?!", "github)/Aturmail/g;
' "${FILES[@]}"

# The AccountMark enum keeps its variant name; undo the prose rule where it hit one.
perl -pi -e 's/^(\s*)Aturmail,$/$1Overlook,/' crates/overlook-app/src/ui/account_mark.rs

# --- 3. Code patches with anchors ----------------------------------------------------------
patch_rs() { # file, perl expression, description: fails if nothing changed and not already applied
  local file=$1 expr=$2 check=$3 what=$4
  grep -q -- "$check" "$file" && return 0
  perl -0pi -e "$expr" "$file"
  grep -q -- "$check" "$file" || die "could not patch $what in $file; update rebrand.sh"
}

# Brand tile: the Atur mark in white on Atur blue, without Overlook's beacon dot.
patch_rs crates/overlook-app/src/ui/mod.rs '
  s/(fn brand_tile\(size: f32\)[^\n]*\n\s*let midnight: Hsla = Rgba::from\(gpui_kit::rgb\()0x101C24/${1}0x2A63E0/;
  s/(\n\s*let ivory: Hsla = Rgba::from\(gpui_kit::rgb\()0xF0EBDD(\)\)\.into\(\);\n\s*let amber)/${1}0xFFFFFF$2/;
  s/\n\s*let amber: Hsla = [^\n]*\n(\s*\/\/ Geometry from [^\n]*\n\s*\/\/ [^\n]*\n)/\n$1/;
  s/\n\s*let dot = size \* 10\. \* 0\.84375 \/ 128\.;\n\s*let dot_cx = [^\n]*\n\s*let dot_cy = [^\n]*//;
  s/\n\s*\.child\(div\(\)\.absolute\(\)\.left\(px\(dot_cx - dot \/ 2\.\)\)[^\n]*\.bg\(amber\)\)//;
' 'rgb(0x2A63E0)' 'brand_tile'

# Updater: no release channel unless one is compiled in, so Aturmail never offers an
# Overlook (or any other) build. Set ATURMAIL_UPDATE_REPO=owner/repo to enable it.
patch_rs crates/overlook-app/src/updater.rs '
  s/pub const REPO: &str = "'"${REPO//\//\\/}"'";/pub const REPO: &str = match option_env!("ATURMAIL_UPDATE_REPO") { Some(repo) => repo, None => "" };/;
  s/(pub fn check_latest\(\) -> Result<ReleaseInfo, String> \{\n)/$1    if REPO.is_empty() {\n        return Err("This build of Aturmail has no update channel.".into());\n    }\n/;
' 'ATURMAIL_UPDATE_REPO' 'the update channel'

# --- 4. Licence and README ------------------------------------------------------------------
grep -q "Dzulfikar Ats Tsauri" LICENSE || perl -0pi -e 's/(Copyright \(c\)[^\n]*Last Refuge[^\n]*\n)/$1Copyright (c) 2026 Dzulfikar Ats Tsauri (Aturmail changes)\n/' LICENSE
grep -q "Dzulfikar Ats Tsauri" LICENSE || die "LICENSE copyright line not found"
cp "$BRAND/README.md" README.md
cp "$BRAND/$APP_ID.metainfo.xml" "packaging/$APP_ID.metainfo.xml"

# --- 5. Leftovers ------------------------------------------------------------------------------
left=$(git grep -n -I -E '\bOverlook\b|lastrefuge|last-refuge' -- crates packaging Makefile scripts install.sh docs \
  ':!crates/**/tests/**' \
  | grep -vE 'lastrefuge\.ai now|"https://lastrefuge\.ai|https://lastrefuge\.ai</a>|LOCATION:Overlook studio|Overlook by Last Refuge|github\.com/last-refuge/overlook|Based on Overlook|AccountMark::Overlook|Self::Overlook|^\S+:\s*Overlook,$|account_mark\.rs:[0-9]+:\s+Overlook,' || true)
if [[ -n $left ]]; then
  echo "rebrand: user-facing Overlook references left (check them):" >&2
  echo "$left" >&2
fi
echo "rebrand: done"

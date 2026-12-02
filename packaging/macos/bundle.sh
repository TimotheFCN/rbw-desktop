#!/usr/bin/env bash
# Builds the macOS app and a disk image holding it into target/packages:
#
# - "Fastwarden.app": the app, with rbw and rbw-agent built from the rbw-ng
#   of packaging/rbw-ng.env (or the checkout in $RBW_NG) in
#   Contents/Helpers, where the app finds them and where code signing
#   expects helper tools;
# - rbw-desktop-macos-ARCH.dmg: the app and a link to Applications, and its
#   checksum in rbw-desktop-macos-ARCH.dmg.sha256.
#
# It signs everything with the hardened runtime: ad hoc by default, which
# runs on this Mac and, once allowed in System Settings, on others; with
# --sign, as a Developer ID for Gatekeeper, and with --notarize also
# notarized. Neither the app nor rbw-agent needs an entitlement: Touch ID
# unlock keeps its key in the Secure Enclave without the keychain, for as
# long as rbw-agent runs. See docs/DEVELOPMENT.md.
#
#     [RBW_NG=path/to/rbw-ng] packaging/macos/bundle.sh [options]
#
# --universal          arm64 and x86_64 in one (default: this Mac's
#                      architecture)
# --sign IDENTITY      a "Developer ID Application" identity from the
#                      keychain
# --notarize           notarize and staple the app and the image, with
#                      NOTARY_PROFILE, a notarytool keychain profile, or an
#                      App Store Connect API key: NOTARY_KEY (the .p8 file),
#                      NOTARY_KEY_ID and NOTARY_ISSUER
# --build-only STAGE   only build: the app, rbw and rbw-agent for each
#                      architecture, checked, and the licences, into STAGE
# --package-only STAGE only package what --build-only left in STAGE: no
#                      cargo, no rbw-ng and nothing of it run; the app, its
#                      signature, the image and notarization
# --dry-run            lay the bundle out with stand-in executables, without
#                      building, signing or an image, and check it; runs on
#                      Linux too, and with --build-only or --package-only
#
# The release workflow builds with --build-only on a runner without
# secrets, then signs with --package-only on one that has them. Without
# either, it does both, with a stage in target/package/macos-stage.
set -euo pipefail

usage() {
	echo "usage: [RBW_NG=path/to/rbw-ng] packaging/macos/bundle.sh [--universal] [--sign IDENTITY]" \
		"[--notarize] [--build-only STAGE | --package-only STAGE] [--dry-run]" >&2
	exit 2
}

universal=0 identity=- notarize=0 dry_run=0 build=1 package=1 stage=""
while [[ $# -gt 0 ]]; do
	case $1 in
	--universal) universal=1; shift ;;
	--sign) [[ $# -ge 2 ]] || usage; identity=$2; shift 2 ;;
	--notarize) notarize=1; shift ;;
	--build-only) [[ $# -ge 2 ]] || usage; package=0 stage=$2; shift 2 ;;
	--package-only) [[ $# -ge 2 ]] || usage; build=0 stage=$2; shift 2 ;;
	--dry-run) dry_run=1; shift ;;
	*) usage ;;
	esac
done
((build || package)) || { echo "--build-only and --package-only exclude each other" >&2; exit 2; }
if ((!package)) && [[ $identity != - ]] || ((!package && notarize)); then
	echo "--sign and --notarize go with --package-only, not --build-only" >&2
	exit 2
fi
if ((!dry_run)) && [[ $(uname -s) != Darwin ]]; then
	echo "packaging/macos/bundle.sh builds on macOS only; this is $(uname -s)." >&2
	echo "--dry-run lays the bundle out and checks it without building." >&2
	exit 1
fi
if ((notarize)) && [[ $identity == - ]]; then
	echo "--notarize needs --sign: Apple notarizes only Developer ID signatures" >&2
	exit 2
fi

root=$(cd "$(dirname "$0")/../.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH" CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-8}
# shellcheck source=packaging/lib.sh
source "$root/packaging/lib.sh"

# GPUI's Metal shaders target macOS 12, and so does everything built here.
minimum_macos=12.0
export MACOSX_DEPLOYMENT_TARGET=$minimum_macos
if ((universal)); then
	targets=(aarch64-apple-darwin x86_64-apple-darwin) arch=universal
elif [[ $(uname -m) == x86_64 && $(uname -s) == Darwin ]]; then
	targets=(x86_64-apple-darwin) arch=x86_64
else
	targets=(aarch64-apple-darwin) arch=arm64
fi
# The architecture this Mac runs natively, whose binaries the build checks.
if [[ $(uname -m) == x86_64 ]]; then
	native=x86_64-apple-darwin
else
	native=aarch64-apple-darwin
fi

dist=$root/target/packages
work=$root/target/package/macos
default_stage=$root/target/package/macos-stage
stage=${stage:-$default_stage}
mkdir -p "$stage"
stage=$(cd "$stage" && pwd)
app=$work/$app_name.app

# The stage: for each target a folder of rbw-desktop, rbw and rbw-agent,
# the licences in Licenses, and what they were built as in build-info, which
# packaging checks against what it is asked for.
build_info() { printf 'version=%s\ntargets=%s\ndry_run=%s\n' "$version" "${targets[*]}" "$dry_run"; }

# The build, which only a Mac can run unless it's a dry run: the binaries,
# checked, and the licences.
build_stage() {
	local target program
	if [[ $stage != "$default_stage" && -n $(ls -A "$stage") && ! -f $stage/build-info ]]; then
		echo "$stage isn't empty and isn't a stage this script made: it won't replace it" >&2
		exit 1
	fi
	rm -rf "$stage" && mkdir -p "$stage"
	# marks the folder as a stage, unfinished until the end
	echo unfinished >"$stage/build-info"
	if ((!dry_run)); then
		local cargo_targets=()
		for target in "${targets[@]}"; do
			rustup target list --installed | grep -qx "$target" || rustup target add "$target"
			cargo_targets+=(--target "$target")
		done
		cargo build --quiet --locked --release "${cargo_targets[@]}" \
			--manifest-path "$root/Cargo.toml" -p rbw-desktop
		rbw_ng_build "${targets[@]}"
	fi
	for target in "${targets[@]}"; do
		mkdir -p "$stage/$target"
		if ((dry_run)); then
			for program in rbw-desktop rbw rbw-agent; do
				printf '#!/bin/sh\n# stands in for %s\n' "$program" >"$stage/$target/$program"
			done
		else
			cp "$root/target/$target/release/rbw-desktop" "$stage/$target/"
			cp "$(rbw_ng_dir "$target")/rbw" "$(rbw_ng_dir "$target")/rbw-agent" "$stage/$target/"
		fi
		chmod 755 "$stage/$target"/*
	done
	if ((!dry_run)); then
		if [[ -d $stage/$native ]]; then
			rbw_ng_check "$stage/$native"
		else
			echo "note: rbw isn't checked: this Mac can't run ${targets[*]}" >&2
		fi
	fi
	licenses "$stage/Licenses" "${targets[@]}"
	build_info >"$stage/build-info"
}

# Fails unless the stage holds what this run packages.
check_stage() {
	local target program
	if [[ ! -f $stage/build-info ]] || [[ $(<"$stage/build-info") != "$(build_info)" ]]; then
		echo "$stage wasn't built for $app_name $version (${targets[*]}): it has" >&2
		cat "$stage/build-info" >&2 2>/dev/null || echo "no build-info" >&2
		exit 1
	fi
	for target in "${targets[@]}"; do
		for program in rbw-desktop rbw rbw-agent; do
			[[ -f $stage/$target/$program ]] || { echo "$stage/$target/$program is missing" >&2; exit 1; }
		done
	done
	[[ -d $stage/Licenses ]] || { echo "$stage/Licenses is missing" >&2; exit 1; }
}

# Makes one binary of a program built for each target: lipo joins them.
binary() {
	local program=$1 out=$2 target built=()
	for target in "${targets[@]}"; do built+=("$stage/$target/$program"); done
	if ((dry_run || ${#built[@]} == 1)); then
		cp "${built[0]}" "$out"
	else
		lipo -create -output "$out" "${built[@]}"
	fi
	chmod 755 "$out"
}

# The macOS steps, which only a Mac can run: signing, the image and
# notarization.

sign() {
	local options=(--force --options runtime --sign "$identity")
	if [[ $identity == - ]]; then
		options+=(--timestamp=none)
	else
		options+=(--timestamp)
	fi
	# the helpers first: signing the bundle seals them as they are
	codesign "${options[@]}" --identifier "$app_id.rbw" "$app/Contents/Helpers/rbw"
	codesign "${options[@]}" --identifier "$app_id.rbw-agent" "$app/Contents/Helpers/rbw-agent"
	codesign "${options[@]}" "$app"
	codesign --verify --strict --deep --verbose=2 "$app"
}

# Submits a file to Apple's notary service, and fails with its log unless
# Apple accepts it.
notarize() {
	local credentials result id status
	if [[ -n ${NOTARY_PROFILE:-} ]]; then
		credentials=(--keychain-profile "$NOTARY_PROFILE")
	else
		credentials=(--key "${NOTARY_KEY:?set NOTARY_PROFILE, or NOTARY_KEY, NOTARY_KEY_ID and NOTARY_ISSUER}"
			--key-id "${NOTARY_KEY_ID:?set NOTARY_KEY_ID}" --issuer "${NOTARY_ISSUER:?set NOTARY_ISSUER}")
	fi
	result=$(xcrun notarytool submit "$1" "${credentials[@]}" --wait --output-format json)
	id=$(python3 -I -c 'import json, sys; print(json.load(sys.stdin)["id"])' <<<"$result")
	status=$(python3 -I -c 'import json, sys; print(json.load(sys.stdin)["status"])' <<<"$result")
	if [[ $status != Accepted ]]; then
		echo "notarization of $(basename "$1"): $status" >&2
		xcrun notarytool log "$id" "${credentials[@]}" >&2 || true
		exit 1
	fi
}

image() {
	local folder=$work/image
	mkdir -p "$folder"
	cp -R "$app" "$folder/"
	ln -s /Applications "$folder/Applications"
	hdiutil create -quiet -volname "$app_name" -srcfolder "$folder" -fs HFS+ -format ULFO -ov "$dmg"
	if [[ $identity != - ]]; then
		codesign --force --timestamp --sign "$identity" "$dmg"
	fi
}

if ((build)); then
	rbw_ng_checkout
	build_stage
	if ((!package)); then
		echo "$stage"
		exit 0
	fi
fi
check_stage

rm -rf "$work" && mkdir -p "$work" "$dist"
contents=$app/Contents
mkdir -p "$contents/MacOS" "$contents/Helpers" "$contents/Resources"
binary rbw-desktop "$contents/MacOS/rbw-desktop"
binary rbw "$contents/Helpers/rbw"
binary rbw-agent "$contents/Helpers/rbw-agent"
sed -e "s|@APP_ID@|$app_id|g" -e "s|@APP_NAME@|$app_name|g" -e "s|@VERSION@|$version|g" \
	-e "s|@MINIMUM_MACOS@|$minimum_macos|g" "$root/packaging/macos/Info.plist" >"$contents/Info.plist"
cp "$root/packaging/icon/AppIcon.icns" "$contents/Resources/AppIcon.icns"
cp -R "$stage/Licenses" "$contents/Resources/Licenses"
python3 -I "$root/packaging/macos/check.py" "$app" "$app_id" "$version" "$minimum_macos"

if ((dry_run)); then
	(cd "$work" && find "$app_name.app" | sort)
	exit 0
fi

sign
if ((notarize)); then
	ditto -c -k --keepParent "$app" "$work/app.zip"
	notarize "$work/app.zip"
	xcrun stapler staple "$app"
	# what Gatekeeper says of the app once downloaded
	spctl --assess --type execute --verbose=2 "$app"
fi
dmg=$dist/rbw-desktop-macos-$arch.dmg
image
if ((notarize)); then
	notarize "$dmg"
	xcrun stapler staple "$dmg"
fi
rm -rf "${dist:?}/$app_name.app"
ditto "$app" "$dist/$app_name.app"
(cd "$dist" && shasum -a 256 "$(basename "$dmg")" >"$(basename "$dmg").sha256")
echo "$dist/$app_name.app"
echo "$dmg"

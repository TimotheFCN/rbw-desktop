# shellcheck shell=bash
# The rbw-ng pinned in packaging/rbw-ng.env, and the checkout of it that
# builds and tests use. Source it from bash with $root set to the
# repository.
# shellcheck disable=SC2154 # root comes from the script that sources this

rbw_ng_repo=TimotheFCN/rbw-ng
rbw_ng_url=https://github.com/$rbw_ng_repo.git

# Sets RBW_NG_VERSION and RBW_NG_REV from packaging/rbw-ng.env, which is
# read, not run.
rbw_ng_pin() {
	local file=$root/packaging/rbw-ng.env
	RBW_NG_VERSION=$(sed -n 's/^RBW_NG_VERSION=\(.*\)$/\1/p' "$file")
	RBW_NG_REV=$(sed -n 's/^RBW_NG_REV=\(.*\)$/\1/p' "$file")
	if [[ -z $RBW_NG_VERSION || -z $RBW_NG_REV ]]; then
		echo "$file needs an RBW_NG_VERSION and an RBW_NG_REV line" >&2
		exit 1
	fi
}

# Sets RBW_NG to the rbw-ng checkout to build and test with, and exports it:
#
# - with RBW_NG set, that checkout, for work on both at once; it says when
#   that isn't the pinned commit;
# - without, the pinned commit, fetched into target/rbw-ng-src, and fetched
#   again only when that checkout is at another commit or was changed.
#
# Also sets rbw_ng_revision, the checkout's commit, and RBW_NG_TARGET_DIR,
# where rbw-ng builds: target/rbw-ng unless set, as CI sets it.
rbw_ng_checkout() {
	rbw_ng_pin
	if [[ -n ${RBW_NG:-} ]]; then
		RBW_NG=$(cd "$RBW_NG" && pwd)
		rbw_ng_revision=$(git -C "$RBW_NG" rev-parse HEAD 2>/dev/null || echo unknown)
		if [[ $rbw_ng_revision != "$RBW_NG_REV" ]]; then
			echo "note: RBW_NG=$RBW_NG is at $rbw_ng_revision, not the pinned rbw-ng" \
				"$RBW_NG_VERSION ($RBW_NG_REV) of packaging/rbw-ng.env" >&2
		fi
	else
		local source=$root/target/rbw-ng-src
		if [[ ! -d $source/.git ||
			$(git -C "$source" rev-parse HEAD 2>/dev/null) != "$RBW_NG_REV" ||
			-n $(git -C "$source" status --porcelain 2>/dev/null) ]]; then
			echo "fetching rbw-ng $RBW_NG_VERSION ($RBW_NG_REV) into $source" >&2
			[[ -d $source/.git ]] || { rm -rf "$source" && git init -q "$source"; }
			git -C "$source" fetch -q --depth=1 "$rbw_ng_url" "$RBW_NG_REV"
			git -C "$source" checkout -q --force --detach "$RBW_NG_REV"
			git -C "$source" clean -q -fd
		fi
		RBW_NG=$source
		rbw_ng_revision=$RBW_NG_REV
	fi
	export RBW_NG
	RBW_NG_TARGET_DIR=${RBW_NG_TARGET_DIR:-$root/target/rbw-ng}
}

# Call it before building the checkout. Cargo tells a package's builds apart
# by version, and stale from fresh by the time of its sources, not by where
# they are: another checkout of the same version, last changed before the
# last build, would pass for built already. So when another one built in
# RBW_NG_TARGET_DIR last, rbw-ng itself is built again; its dependencies
# stay.
rbw_ng_forget_other_checkout() {
	local stamp=$RBW_NG_TARGET_DIR/checkout dir
	# its own target folder has only its own builds
	[[ $RBW_NG_TARGET_DIR == "$RBW_NG"/* ]] && return
	[[ $(cat "$stamp" 2>/dev/null) == "$RBW_NG" ]] && return
	local clean=(cargo clean --release --package rbw-ng --target-dir "$RBW_NG_TARGET_DIR"
		--manifest-path "$RBW_NG/Cargo.toml")
	# Cargo cleans only a folder with this mark, which it leaves in those it
	# makes itself, not in one that is there already.
	mkdir -p "$RBW_NG_TARGET_DIR"
	[[ -e $RBW_NG_TARGET_DIR/CACHEDIR.TAG ]] ||
		echo "Signature: 8a477f597d28d172789f06886806bc55" >"$RBW_NG_TARGET_DIR/CACHEDIR.TAG"
	"${clean[@]}"
	for dir in "$RBW_NG_TARGET_DIR"/*-*-*/; do
		[[ -d $dir ]] && "${clean[@]}" --target "$(basename "$dir")"
	done
	echo "$RBW_NG" >"$stamp"
}

# Makes a bare, treeless clone of rbw-ng's branches and tags in a new
# folder, which it prints: enough to compare commits, cheaply.
rbw_ng_history() {
	local clone
	clone=$(mktemp -d "${TMPDIR:-/tmp}/rbw-ng-history.XXXXXX")
	git clone -q --bare --filter=tree:0 "$rbw_ng_url" "$clone"
	echo "$clone"
}

# The commit of an rbw-ng tag, peeled, or nothing.
rbw_ng_tag_commit() {
	local refs
	refs=$(git ls-remote "$rbw_ng_url" "refs/tags/$1" "refs/tags/$1^{}")
	# an annotated tag's commit is on its peeled line
	awk -v tag="refs/tags/$1" '$2 == tag { plain = $1 } $2 == tag "^{}" { peeled = $1 }
		END { print peeled ? peeled : plain }' <<<"$refs"
}

# A GET of GitHub's REST API, with GH_TOKEN or GITHUB_TOKEN when set: the
# body on stdout, failing on an HTTP error.
github_api() {
	local token=${GH_TOKEN:-${GITHUB_TOKEN:-}}
	if [[ -n $token ]]; then
		curl -fsSL -H "Accept: application/vnd.github+json" \
			-H @<(printf 'Authorization: Bearer %s\n' "$token") "https://api.github.com/$1"
	else
		curl -fsSL -H "Accept: application/vnd.github+json" "https://api.github.com/$1"
	fi
}

# A field of the JSON on stdin, by a Python expression on `j`.
json_field() { python3 -I -c "import json, sys; j = json.load(sys.stdin); print($1)"; }

# Whether version $1 is $2 or earlier.
version_le() { [[ $(printf '%s\n' "$1" "$2" | sort -V | head -1) == "$1" ]]; }

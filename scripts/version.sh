#!/bin/bash
# The one place that reads and changes Koma's version.
#
#   scripts/version.sh current
#   scripts/version.sh check [--tag vX.Y.Z]
#   scripts/version.sh bump <patch|minor|major|X.Y.Z>
#
# `Cargo.toml` is the single source of truth. `Cargo.lock`, the Homebrew cask
# and `CHANGELOG.md` must agree with it; CI and the release workflow run
# `check`, and `bump` keeps all four files in step.
#
# SemVer 2.0.0 core and pre-release forms are accepted; build metadata is not
# part of Koma's version (the commit SHA is reported separately by --version).
set -euo pipefail
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CARGO_TOML="$ROOT/Cargo.toml"
CARGO_LOCK="$ROOT/Cargo.lock"
CASK="$ROOT/packaging/homebrew/koma.rb"
CHANGELOG="$ROOT/CHANGELOG.md"

# Keep a Changelog + SemVer: 1.2.3, 1.2.3-rc.1, 0.1.0-beta.2.
SEMVER_RE='^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'

TEMP_FILE=""
BUMP_BACKUP=""
BUMP_ACTIVE=0
BUMP_OK=0

die() {
    printf 'version: error: %s\n' "$*" >&2
    exit 1
}

cleanup() {
    if [ "$BUMP_ACTIVE" -eq 1 ] && [ "$BUMP_OK" -ne 1 ]; then
        if [ -n "$BUMP_BACKUP" ] && [ -d "$BUMP_BACKUP" ]; then
            cp -p "$BUMP_BACKUP/Cargo.toml" "$CARGO_TOML"
            cp -p "$BUMP_BACKUP/Cargo.lock" "$CARGO_LOCK"
            cp -p "$BUMP_BACKUP/koma.rb" "$CASK"
            cp -p "$BUMP_BACKUP/CHANGELOG.md" "$CHANGELOG"
            printf 'version: bump failed; restored Cargo.toml, Cargo.lock, the cask and CHANGELOG.md\n' >&2
        fi
    fi
    [ -n "$TEMP_FILE" ] && rm -f "$TEMP_FILE"
    [ -n "$BUMP_BACKUP" ] && rm -rf "$BUMP_BACKUP"
    return 0
}
trap cleanup EXIT

require_file() {
    [ -f "$1" ] || die "missing $1"
}

# The `version` key in [package], not a dependency's version.
cargo_version() {
    awk '
        /^\[package\]/ { package = 1; next }
        /^\[/ { package = 0 }
        package && !found && /^version[[:space:]]*=/ {
            if (match($0, /"[^"]*"/)) {
                print substr($0, RSTART + 1, RLENGTH - 2)
                found = 1
                exit
            }
        }
    ' "$CARGO_TOML"
}

lock_version() {
    awk '
        /^name = "koma"$/ { package = 1; next }
        package && !found && /^version[[:space:]]*=/ {
            if (match($0, /"[^"]*"/)) {
                print substr($0, RSTART + 1, RLENGTH - 2)
                found = 1
                exit
            }
        }
    ' "$CARGO_LOCK"
}

cask_version() {
    awk '
        !found && /^[[:space:]]*version[[:space:]]+"/ {
            if (match($0, /"[^"]*"/)) {
                print substr($0, RSTART + 1, RLENGTH - 2)
                found = 1
                exit
            }
        }
    ' "$CASK"
}

semver_ok() {
    printf '%s\n' "$1" | grep -Eq "$SEMVER_RE"
}

# Prints -1, 0 or 1: the SemVer 2.0.0 precedence of $1 relative to $2.
semver_cmp() {
    local a="$1" b="$2"
    local a_core="${a%%-*}" b_core="${b%%-*}"
    local a_pre="" b_pre=""
    case "$a" in *-*) a_pre="${a#*-}" ;; esac
    case "$b" in *-*) b_pre="${b#*-}" ;; esac

    local a_major a_minor a_patch b_major b_minor b_patch
    IFS=. read -r a_major a_minor a_patch <<< "$a_core"
    IFS=. read -r b_major b_minor b_patch <<< "$b_core"

    if [ "$((10#$a_major))" -ne "$((10#$b_major))" ]; then
        [ "$((10#$a_major))" -gt "$((10#$b_major))" ] && printf '1\n' || printf '%s\n' '-1'
        return
    fi
    if [ "$((10#$a_minor))" -ne "$((10#$b_minor))" ]; then
        [ "$((10#$a_minor))" -gt "$((10#$b_minor))" ] && printf '1\n' || printf '%s\n' '-1'
        return
    fi
    if [ "$((10#$a_patch))" -ne "$((10#$b_patch))" ]; then
        [ "$((10#$a_patch))" -gt "$((10#$b_patch))" ] && printf '1\n' || printf '%s\n' '-1'
        return
    fi

    # A release has higher precedence than any pre-release of the same core.
    if [ -z "$a_pre" ] && [ -z "$b_pre" ]; then
        printf '0\n'
        return
    fi
    if [ -z "$a_pre" ]; then
        printf '1\n'
        return
    fi
    if [ -z "$b_pre" ]; then
        printf '%s\n' '-1'
        return
    fi

    local -a a_ids b_ids
    IFS=. read -r -a a_ids <<< "$a_pre"
    IFS=. read -r -a b_ids <<< "$b_pre"
    local i max="${#a_ids[@]}"
    [ "${#b_ids[@]}" -gt "$max" ] && max="${#b_ids[@]}"

    for ((i = 0; i < max; i++)); do
        # A shorter identifier list has lower precedence when all preceding
        # identifiers are equal.
        if [ "$i" -ge "${#a_ids[@]}" ]; then
            printf '%s\n' '-1'
            return
        fi
        if [ "$i" -ge "${#b_ids[@]}" ]; then
            printf '1\n'
            return
        fi

        local a_id="${a_ids[$i]}" b_id="${b_ids[$i]}"
        local a_numeric=0 b_numeric=0
        case "$a_id" in '' | *[!0-9]*) ;; *) a_numeric=1 ;; esac
        case "$b_id" in '' | *[!0-9]*) ;; *) b_numeric=1 ;; esac

        if [ "$a_numeric" -eq 1 ] && [ "$b_numeric" -eq 1 ]; then
            if [ "$((10#$a_id))" -ne "$((10#$b_id))" ]; then
                [ "$((10#$a_id))" -gt "$((10#$b_id))" ] && printf '1\n' || printf '%s\n' '-1'
                return
            fi
        elif [ "$a_numeric" -eq 1 ]; then
            # Numeric identifiers always have lower precedence than
            # alphanumeric ones.
            printf '%s\n' '-1'
            return
        elif [ "$b_numeric" -eq 1 ]; then
            printf '1\n'
            return
        elif [ "$a_id" != "$b_id" ]; then
            if [[ "$a_id" < "$b_id" ]]; then
                printf '%s\n' '-1'
            else
                printf '1\n'
            fi
            return
        fi
    done
    printf '0\n'
}

changelog_has_unreleased() {
    awk '/^## \[Unreleased\]/ { found = 1 } END { exit found ? 0 : 1 }' "$CHANGELOG"
}

changelog_has_version() {
    awk -v v="$1" '
        $0 == "## [" v "]" || index($0, "## [" v "] ") == 1 { found = 1 }
        END { exit found ? 0 : 1 }
    ' "$CHANGELOG"
}

# A release heading is not a release: at least one non-blank line of prose or
# a list item must follow it before the next '## ' heading. Sub-headings such as
# '### Added' do not count on their own.
changelog_version_has_notes() {
    awk -v v="$1" '
        $0 == "## [" v "]" || index($0, "## [" v "] ") == 1 { inside = 1; next }
        inside && /^## / { exit }
        inside && /^###/ { next }
        inside && NF > 0 { found = 1; exit }
        END { exit found ? 0 : 1 }
    ' "$CHANGELOG"
}

check_versions() {
    local tag="${1:-}"

    require_file "$CARGO_TOML"
    require_file "$CARGO_LOCK"
    require_file "$CASK"
    require_file "$CHANGELOG"

    local cargo lock cask
    cargo="$(cargo_version)"
    lock="$(lock_version)"
    cask="$(cask_version)"

    [ -n "$cargo" ] || die "could not read the [package] version from Cargo.toml"
    semver_ok "$cargo" || die "Cargo.toml version '$cargo' is not SemVer 2.0.0 (expected X.Y.Z or X.Y.Z-pre)"
    [ -n "$lock" ] || die "could not find the koma package in Cargo.lock"
    [ "$lock" = "$cargo" ] || die "Cargo.lock has koma $lock, but Cargo.toml has $cargo"
    [ -n "$cask" ] || die "could not read version from packaging/homebrew/koma.rb"
    [ "$cask" = "$cargo" ] || die "packaging/homebrew/koma.rb has $cask, but Cargo.toml has $cargo"
    changelog_has_unreleased || die "CHANGELOG.md is missing the '## [Unreleased]' section"

    if [ -n "$tag" ]; then
        case "$tag" in
            v*) ;;
            *) die "tag '$tag' must start with 'v' (for example v$cargo)" ;;
        esac
        local tag_version="${tag#v}"
        semver_ok "$tag_version" || die "tag '$tag' does not contain a SemVer 2.0.0 version"
        [ "$tag_version" = "$cargo" ] ||
            die "tag '$tag' does not match Cargo.toml version '$cargo'"
        changelog_has_version "$tag_version" ||
            die "CHANGELOG.md has no '## [$tag_version]' release entry"
        changelog_version_has_notes "$tag_version" ||
            die "CHANGELOG.md '## [$tag_version]' section is empty; add release notes before tagging"
        printf 'version: OK %s (Cargo.toml = Cargo.lock = cask; tag %s; CHANGELOG entry present and non-empty)\n' "$cargo" "$tag"
    else
        printf 'version: OK %s (Cargo.toml = Cargo.lock = cask; CHANGELOG Unreleased present)\n' "$cargo"
    fi
}

# Write a file via a sibling temporary + rename. The old contents stay in place
# until the new contents are complete.
new_temp() {
    TEMP_FILE="$(mktemp "${1}.XXXXXX")"
}

commit_temp() {
    local file="$1" mode
    mode="$(stat -f '%Lp' "$file" 2>/dev/null || stat -c '%a' "$file")"
    chmod "$mode" "$TEMP_FILE"
    mv "$TEMP_FILE" "$file"
    TEMP_FILE=""
}

write_cargo_version() {
    local version="$1"
    new_temp "$CARGO_TOML"
    awk -v v="$version" '
        /^\[package\]/ { package = 1; print; next }
        /^\[/ { package = 0 }
        package && !replaced && /^version[[:space:]]*=/ {
            print "version = \"" v "\""
            replaced = 1
            next
        }
        { print }
        END { if (!replaced) exit 3 }
    ' "$CARGO_TOML" > "$TEMP_FILE"
    commit_temp "$CARGO_TOML"
}

write_cask_version() {
    local version="$1"
    new_temp "$CASK"
    awk -v v="$version" '
        !replaced && /^[[:space:]]*version[[:space:]]+"/ {
            match($0, /^[[:space:]]*/)
            print substr($0, 1, RLENGTH) "version \"" v "\""
            replaced = 1
            next
        }
        { print }
        END { if (!replaced) exit 3 }
    ' "$CASK" > "$TEMP_FILE"
    commit_temp "$CASK"
}

write_changelog_entry() {
    local version="$1" date="$2"
    if changelog_has_version "$version"; then
        return 0
    fi
    new_temp "$CHANGELOG"
    awk -v v="$version" -v d="$date" '
        { print }
        /^## \[Unreleased\]/ && !inserted {
            print ""
            print "## [" v "] - " d
            inserted = 1
        }
        END { if (!inserted) exit 3 }
    ' "$CHANGELOG" > "$TEMP_FILE"
    commit_temp "$CHANGELOG"
}

# Print the version a bump would produce without writing anything. Both
# `bump` and `next` go through here so a --dry-run release plan cannot drift
# from the real bump.
compute_target() {
    local requested="$1"
    local current major minor patch_and_pre patch target order

    current="$(cargo_version)"
    [ -n "$current" ] || die "could not read the [package] version from Cargo.toml"
    semver_ok "$current" || die "current version '$current' is not SemVer 2.0.0"

    IFS=. read -r major minor patch_and_pre <<< "$current"
    patch="${patch_and_pre%%-*}"

    case "$requested" in
        patch) target="$((10#$major)).$((10#$minor)).$((10#$patch + 1))" ;;
        minor) target="$((10#$major)).$((10#$minor + 1)).0" ;;
        major) target="$((10#$major + 1)).0.0" ;;
        *)
            target="$requested"
            semver_ok "$target" ||
                die "target '$target' is not SemVer 2.0.0 and is not patch, minor or major"
            ;;
    esac

    semver_ok "$target" || die "computed target '$target' is not SemVer 2.0.0"
    order="$(semver_cmp "$current" "$target")"
    [ "$order" = "-1" ] || die "target $target must be greater than current version $current"
    printf '%s\n' "$target"
}

bump() {
    local requested="$1"
    require_file "$CARGO_TOML"
    require_file "$CARGO_LOCK"
    require_file "$CASK"
    require_file "$CHANGELOG"

    local current target
    current="$(cargo_version)"
    [ -n "$current" ] || die "could not read the [package] version from Cargo.toml"
    semver_ok "$current" || die "current version '$current' is not SemVer 2.0.0"
    changelog_has_unreleased || die "CHANGELOG.md is missing the '## [Unreleased]' section"
    target="$(compute_target "$requested")"

    BUMP_BACKUP="$(mktemp -d)"
    cp -p "$CARGO_TOML" "$BUMP_BACKUP/Cargo.toml"
    cp -p "$CARGO_LOCK" "$BUMP_BACKUP/Cargo.lock"
    cp -p "$CASK" "$BUMP_BACKUP/koma.rb"
    cp -p "$CHANGELOG" "$BUMP_BACKUP/CHANGELOG.md"
    BUMP_ACTIVE=1

    echo "==> bump $current -> $target"
    write_cargo_version "$target"
    write_cask_version "$target"

    # Cargo rewrites the root package entry in Cargo.lock without touching the
    # dependency graph. This also type-checks the tree after the edit.
    echo "==> cargo check --quiet (sync Cargo.lock)"
    (cd "$ROOT" && cargo check --quiet)

    local locked
    locked="$(lock_version)"
    [ "$locked" = "$target" ] || die "Cargo.lock still has koma $locked after cargo check (expected $target)"

    write_changelog_entry "$target" "$(date +%F)"
    check_versions

    BUMP_OK=1
    echo
    echo "version: $target"
    echo "next:"
    echo "  1. review:   git diff -- Cargo.toml Cargo.lock packaging/homebrew/koma.rb CHANGELOG.md"
    echo "  2. gate:     ./scripts/version.sh check --tag v$target"
    echo "  3. commit:   git add -A && git commit -m \"chore(release): v$target\""
    echo "  4. tag:      git tag -a v$target -m \"Koma v$target\""
    echo "  5. publish:  CODESIGN_IDENTITY=... NOTARY_PROFILE=... ./scripts/notarize.sh"
}

usage() {
    cat <<'USAGE'
usage: scripts/version.sh <command>

  current                          print the Cargo.toml version
  check [--tag vX.Y.Z]             verify Cargo.toml, Cargo.lock, the cask and
                                   CHANGELOG.md (and a release tag, if given)
  bump <patch|minor|major|X.Y.Z>   move all files to a new SemVer version
  next <patch|minor|major|X.Y.Z>   print the version bump would use (read-only)

Cargo.toml is the single source of truth. Tags are v<version>.
USAGE
}

command="${1:-}"
[ -n "$command" ] || {
    usage >&2
    exit 2
}
shift

case "$command" in
    current)
        [ "$#" -eq 0 ] || die "current takes no arguments"
        require_file "$CARGO_TOML"
        version="$(cargo_version)"
        [ -n "$version" ] || die "could not read the [package] version from Cargo.toml"
        semver_ok "$version" || die "Cargo.toml version '$version' is not SemVer 2.0.0"
        printf '%s\n' "$version"
        ;;
    check)
        tag=""
        tag_given=0
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --tag)
                    [ "$#" -ge 2 ] || die "--tag needs a value (vX.Y.Z)"
                    tag="$2"
                    tag_given=1
                    shift 2
                    ;;
                --tag=*)
                    tag="${1#--tag=}"
                    tag_given=1
                    shift
                    ;;
                *) die "unknown check argument '$1'" ;;
            esac
        done
        if [ "$tag_given" -eq 1 ]; then
            [ -n "$tag" ] || die "--tag needs a non-empty value (vX.Y.Z)"
        fi
        check_versions "$tag"
        ;;
    bump)
        [ "$#" -eq 1 ] || die "bump needs exactly one of patch, minor, major or X.Y.Z"
        bump "$1"
        ;;
    next)
        [ "$#" -eq 1 ] || die "next needs exactly one of patch, minor, major or X.Y.Z"
        compute_target "$1"
        ;;
    help | -h | --help)
        usage
        ;;
    *)
        usage >&2
        exit 2
        ;;
esac

#!/usr/bin/env bash
# The mirror image's registry steps in the release workflow
# (.github/workflows/release.yml), through the OCI distribution API with curl
# and jq. A manifest goes in by its own digest with no tag, and a tag is a
# byte-for-byte copy of it, so every tag names exactly the digest that was
# attested.
#   registry.sh push <manifest>    PUT the file under its sha256 digest; prints it
#   registry.sh tag <digest> <tag> point <tag> at <digest>; the same digest is
#                                  a no-op, another one is refused: a published
#                                  version never moves
#   registry.sh latest             reconcile :latest with the highest stable
#                                  version (vMAJOR.MINOR.PATCH) the registry
#                                  holds, until a read-back has agreed for
#                                  SETTLE_MS (below): see latest()
#   registry.sh --self-test        the version choice, the paging and
#                                  interleaved releases, offline
# Environment: IMAGE (registry/owner/name), REGISTRY_USER, REGISTRY_TOKEN.
set -euo pipefail

ACCEPT='application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json'
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

fail() { echo "registry: $*" >&2; exit 1; }
host() { echo "${IMAGE%%/*}"; }
repo() { echo "${IMAGE#*/}"; }
digest_of() { echo "sha256:$(sha256sum "$1" | cut -d' ' -f1)"; }
now_ms() { local t=${EPOCHREALTIME/[.,]/}; echo $((10#$t / 1000)); }

# The registry has no compare-and-set, so :latest is made to converge by
# bounds. A job writes only from a listing at most BUDGET_MS old, through a
# PUT cut off at PUT_MAX seconds, so a write chosen from a listing that
# missed a new version lands at most BUDGET_MS + PUT_MAX after that listing,
# which came before the new version was tagged. The new version's own job
# tags first and then keeps reconciling until its read-backs have agreed for
# SETTLE_MS, longer than that bound: any such stale write, from an older job
# that finishes last or one interrupted just after writing, lands while it
# still watches, and it writes the highest version again.
BUDGET_MS=10000
PUT_MAX=15
SETTLE_MS=30000
POLL=2
DEADLINE_MS=420000

login() {
  BEARER=$(curl -fsS -u "$REGISTRY_USER:$REGISTRY_TOKEN" \
    "https://$(host)/token?service=$(host)&scope=repository:$(repo):pull,push" | jq -er .token) ||
    fail "no token for $(repo)"
}

# The manifest <ref> names, into <out>; fails (status 1) only when absent.
get() { # <ref> <out>
  local code
  code=$(curl -sS -o "$2" -w '%{http_code}' -H "Authorization: Bearer $BEARER" \
    -H "Accept: $ACCEPT" "https://$(host)/v2/$(repo)/manifests/$1")
  case "$code" in
    200) return 0 ;;
    404) return 1 ;;
    *) fail "GET manifest $1 answered $code" ;;
  esac
}

put() { # <file> <ref>
  local type
  type=$(jq -er .mediaType "$1") || fail "$1 names no mediaType"
  curl -fsS --max-time "$PUT_MAX" -o /dev/null -X PUT -H "Authorization: Bearer $BEARER" \
    -H "Content-Type: $type" --data-binary "@$1" "https://$(host)/v2/$(repo)/manifests/$2" ||
    fail "PUT manifest $2 failed"
}

# The next page a tags/list response's headers point to, if any.
next_page() { # <headers-file>
  local next
  next=$(tr -d '\r' <"$1" | sed -n 's/^[Ll]ink:[[:space:]]*<\([^>]*\)>.*rel="next".*/\1/p')
  case "$next" in
    "") ;;
    /*) echo "https://$(host)$next" ;;
    *) echo "$next" ;;
  esac
}

tags() {
  local url
  url="https://$(host)/v2/$(repo)/tags/list?n=1000"
  while [ -n "$url" ]; do
    curl -fsS -D "$WORK/headers" -o "$WORK/page" -H "Authorization: Bearer $BEARER" "$url" ||
      fail "cannot list tags"
    jq -r '.tags // [] | .[]' "$WORK/page"
    url=$(next_page "$WORK/headers")
  done
}

# The highest stable version among the tags on stdin; nothing when none.
highest() {
  { grep -E '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$' || true; } | sort -V | tail -n 1
}

push() { # <manifest>
  local digest
  digest=$(digest_of "$1")
  put "$1" "$digest"
  echo "$digest"
}

tag() { # <digest> <tag>
  local have
  get "$1" "$WORK/want" || fail "no manifest $1"
  [ "$(digest_of "$WORK/want")" = "$1" ] || fail "$1 came back as other bytes"
  if get "$2" "$WORK/have"; then
    have=$(digest_of "$WORK/have")
    [ "$have" = "$1" ] || fail ":$2 already names $have; a published version never moves"
    echo ":$2 already names $1"
    return
  fi
  put "$WORK/want" "$2"
  echo ":$2 -> $1"
}

# Returns only on a read-back that agrees, after agreeing reads have spanned
# SETTLE_MS with no disagreement between them (the bounds above).
latest() {
  local dir start listed top want have agreed=""
  dir=$(mktemp -d "$WORK/latest.XXXXXX")
  start=$(now_ms)
  while [ $(($(now_ms) - start)) -lt "$DEADLINE_MS" ]; do
    listed=$(now_ms)
    top=$(tags | highest)
    [ -n "$top" ] || fail "no stable version is published"
    get "$top" "$dir/top" || fail ":$top is listed but has no manifest"
    want=$(digest_of "$dir/top")
    have=""
    if get latest "$dir/latest"; then have=$(digest_of "$dir/latest"); fi
    if [ "$have" = "$want" ]; then
      agreed=${agreed:-$listed}
      if [ $(($(now_ms) - agreed)) -ge "$SETTLE_MS" ]; then
        echo ":latest names $top ($want), read back steady for ${SETTLE_MS}ms"
        return
      fi
    else
      agreed=""
      if [ $(($(now_ms) - listed)) -le "$BUDGET_MS" ]; then
        put "$dir/top" latest
        echo ":latest -> $top ($want); reading back"
      fi
    fi
    sleep "$POLL"
  done
  fail ":latest did not settle on the highest version in $((DEADLINE_MS / 1000))s"
}

# A registry in a directory (one file per tag) and two release jobs racing
# on it: A, the older, lists before B's version exists; the hooks below,
# set per job, slow or cut A short. Prints :latest's tag when both are done.
race() { # <settle-ms> <job A's hooks>
  local reg=$WORK/reg a b
  rm -rf "$reg" "$WORK"/*.listed "$WORK"/*.log && mkdir -p "$reg"
  echo '{"v":"v1.0.0"}' >"$reg/v1.0.0"
  SETTLE_MS=$1
  (eval "$2"; latest) >"$WORK/a.log" 2>&1 &
  a=$!
  until [ -e "$WORK/a.listed" ]; do sleep 0.01; done
  echo '{"v":"v1.1.0"}' >"$reg/v1.1.0"
  (latest) >"$WORK/b.log" 2>&1 &
  b=$!
  wait "$a" || fail "job A failed: $(cat "$WORK/a.log")"
  wait "$b" || fail "job B failed: $(cat "$WORK/b.log")"
  jq -r .v "$reg/latest"
}

race_test() {
  REG=$WORK/reg BUDGET_MS=300 POLL=0.05 DEADLINE_MS=20000
  get() { [ -f "$REG/$1" ] && cp "$REG/$1" "$2"; }
  put() {
    [ -z "${PUT_DELAY:-}" ] || sleep "$PUT_DELAY"
    cp "$1" "$REG/.put.$BASHPID" && mv "$REG/.put.$BASHPID" "$REG/$2"
    [ -z "${PUT_EXIT:-}" ] || exit 0
  }
  tags() { # A's first listing marks the moment it has listed, then may stall
    ls "$REG"
    if [ -n "${MARK:-}" ] && [ ! -e "$WORK/$MARK.listed" ]; then
      touch "$WORK/$MARK.listed"
      [ -z "${LIST_DELAY:-}" ] || sleep "$LIST_DELAY"
    fi
  }
  local got
  got=$(race 1500 'MARK=a PUT_DELAY=0.5')
  [ "$got" = v1.1.0 ] || fail "an older job that wrote last left :latest at $got"
  got=$(race 1500 'MARK=a PUT_DELAY=0.5 PUT_EXIT=1')
  [ "$got" = v1.1.0 ] || fail "an older job interrupted after its write left :latest at $got"
  # The control: without the settle window the same race ends stale.
  got=$(race 0 'MARK=a PUT_DELAY=0.5 PUT_EXIT=1')
  [ "$got" = v1.0.0 ] || fail "the race did not reproduce without the settle window"
  got=$(race 1500 'MARK=a LIST_DELAY=0.5')
  [ "$got" = v1.1.0 ] || fail "a slow listing left :latest at $got"
  ! grep -q 'v1.0.0' "$WORK/a.log" || fail "a write came from a listing older than the budget"
}

self_test() {
  local got
  got=$(printf '%s\n' v1.9.0 v1.10.0 v2.0.0-rc.1 v01.0.0 latest v1.10.0-beta \
    sha256-abc.att v3 v1.10.0 | highest)
  [ "$got" = v1.10.0 ] || fail "highest of the mixed tags was '$got', not v1.10.0"
  got=$(printf '%s\n' v2.0.0-rc.1 latest | highest)
  [ -z "$got" ] || fail "a prerelease counted as stable: '$got'"
  IMAGE=ghcr.io/flareaf/flare-mirror
  printf 'HTTP/2 200\r\nlink: </v2/flareaf/flare-mirror/tags/list?last=v1&n=1000>; rel="next"\r\n\r\n' >"$WORK/h"
  got=$(next_page "$WORK/h")
  [ "$got" = 'https://ghcr.io/v2/flareaf/flare-mirror/tags/list?last=v1&n=1000' ] ||
    fail "the next page was '$got'"
  printf 'HTTP/2 200\r\ncontent-type: application/json\r\n\r\n' >"$WORK/h"
  [ -z "$(next_page "$WORK/h")" ] || fail "a last page pointed further"
  race_test
  echo ok
}

case "${1:-}" in
  --self-test) self_test ;;
  push) [ $# -eq 2 ] || fail "usage: registry.sh push <manifest>"; login; push "$2" ;;
  tag) [ $# -eq 3 ] || fail "usage: registry.sh tag <digest> <tag>"; login; tag "$2" "$3" ;;
  latest) [ $# -eq 1 ] || fail "usage: registry.sh latest"; login; latest ;;
  *) fail "usage: registry.sh push <manifest> | tag <digest> <tag> | latest | --self-test" ;;
esac

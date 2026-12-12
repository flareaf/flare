#!/usr/bin/env bash
# The Developer Certificate of Origin check (CONTRIBUTING.md): every
# non-merge commit carries a `Signed-off-by:` trailer whose email is exactly
# its author's. Two ways in, one judgement:
#   dco.sh <base> <head>          the non-merge commits of <base>..<head> in
#                                 the repository in the current directory
#   dco.sh --api <pages> <count>  a pull request's commits as the REST API
#                                 lists them (each page's `commits` of
#                                 compare/{base}...{head}, the event's own
#                                 SHAs, concatenated), which must number
#                                 <count>
# CI uses --api from the base branch (.github/workflows/dco.yml): the pull
# request is only data, never checked out or run. A range git cannot list,
# or an API listing short of the pull request's commit count, fails the
# check. `dco.sh --self-test` proves both on scratch data.
set -euo pipefail

# Does <message> carry a Signed-off-by trailer whose email is exactly <email>?
# git's own trailer parser reads it, unfolding continuation lines.
signed_off() { # <email> <message>
  local emails
  emails=$(git interpret-trailers --parse <<<"$2" |
    sed -n 's/^[Ss][Ii][Gg][Nn][Ee][Dd]-[Oo][Ff][Ff]-[Bb][Yy]:.*<\([^<>]*\)>[[:space:]]*$/\1/p')
  grep -qxF -- "$1" <<<"$emails"
}

judge() { # <sha> <email> <message>; prints a refusal and fails
  [ -n "$2" ] && signed_off "$2" "$3" && return 0
  echo "commit $1 lacks Signed-off-by: ... <$2> (git commit -s)" >&2
  return 1
}

check_range() { # <base> <head>
  local bad=0 shas sha
  if ! shas=$(git rev-list --no-merges "$1..$2"); then
    echo "dco: cannot list commits in $1..$2" >&2
    return 1
  fi
  for sha in $shas; do
    judge "$sha" "$(git log -1 --format=%ae "$sha")" "$(git log -1 --format=%B "$sha")" || bad=1
  done
  return "$bad"
}

check_api() { # <pages-file> <expected-count>
  local bad=0 listed sha email message i n
  if ! listed=$(jq -cs 'add | map({sha, email: .commit.author.email, message: .commit.message, merge: (.parents | length > 1)})' "$1"); then
    echo "dco: cannot read the pull request's commits from $1" >&2
    return 1
  fi
  n=$(jq length <<<"$listed")
  if [ "$n" != "$2" ]; then
    echo "dco: the API listed $n of the pull request's $2 commits" >&2
    return 1
  fi
  for ((i = 0; i < n; i++)); do
    [ "$(jq -r ".[$i].merge" <<<"$listed")" = false ] || continue
    sha=$(jq -r ".[$i].sha" <<<"$listed")
    email=$(jq -r ".[$i].email // empty" <<<"$listed")
    message=$(jq -r ".[$i].message // empty" <<<"$listed")
    judge "$sha" "$email" "$message" || bad=1
  done
  return "$bad"
}

# One API page holding a commit: <sha> <email> <message> [parent count].
page() {
  jq -n --arg sha "$1" --arg email "$2" --arg message "$3" --argjson parents "${4:-1}" \
    '[{sha: $sha, commit: {author: {email: $email}, message: $message}, parents: [range($parents) | {sha: "p"}]}]'
}

self_test() {
  local dir
  dir=$(mktemp -d)
  trap 'rm -rf "$dir"' RETURN
  export GIT_AUTHOR_NAME=Ada GIT_AUTHOR_EMAIL=ada@example.org
  export GIT_COMMITTER_NAME=Ada GIT_COMMITTER_EMAIL=ada@example.org
  git -C "$dir" init -q && cd "$dir"
  git commit -q --allow-empty -m base
  git commit -q --allow-empty -s -m signed
  check_range HEAD~1 HEAD || { echo "signed commit refused" >&2; return 1; }
  git commit -q --allow-empty -m unsigned
  if check_range HEAD~1 HEAD 2>/dev/null; then echo "unsigned commit passed" >&2; return 1; fi
  git commit -q --allow-empty -m near -m 'Signed-off-by: Ada <xada@example.org.evil>'
  if check_range HEAD~1 HEAD 2>/dev/null; then echo "a near-miss email passed" >&2; return 1; fi
  if check_range 0000000000000000000000000000000000000000 HEAD 2>/dev/null; then
    echo "an unlistable range passed" >&2
    return 1
  fi

  local ok='subject

Signed-off-by: Ada <ada@example.org>'
  { page a ada@example.org "$ok"; page b ada@example.org 'merge' 2; } >two.json
  check_api two.json 2 || { echo "signed API commits refused" >&2; return 1; }
  if check_api two.json 3 2>/dev/null; then echo "a short API listing passed" >&2; return 1; fi
  { page a ada@example.org "$ok"; page c ada@example.org 'no trailer'; } >bad.json
  if check_api bad.json 2 2>/dev/null; then echo "an unsigned API commit passed" >&2; return 1; fi
  page d eve@example.org "$ok" >eve.json
  if check_api eve.json 1 2>/dev/null; then echo "another author's sign-off passed" >&2; return 1; fi
  page e '' 'no trailer' >blank.json
  if check_api blank.json 1 2>/dev/null; then echo "an empty author email passed" >&2; return 1; fi
  echo 'not json' >junk.json
  if check_api junk.json 1 2>/dev/null; then echo "an unreadable listing passed" >&2; return 1; fi
  echo ok
}

case "${1:-}" in
  --self-test) self_test ;;
  --api) [ $# -eq 3 ] || { echo "usage: dco.sh --api <pages> <count>" >&2; exit 2; }
     check_api "$2" "$3" && echo "dco: all $3 commits are signed off" ;;
  *) [ $# -eq 2 ] || { echo "usage: dco.sh <base> <head> | --api <pages> <count> | --self-test" >&2; exit 2; }
     check_range "$1" "$2" && echo "dco: every commit in $1..$2 is signed off" ;;
esac

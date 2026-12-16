#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
set -eu
DIR=$(dirname "$0")
ERROR_LOG="$DIR/runner-error.log"
fail() {
  code=$1
  shift
  printf '%s\n' "$*" >&2
  printf '%s\n' "$*" > "$ERROR_LOG"
  exit "$code"
}
if [ "$#" -ne 2 ] || [ "$1" != "app-server" ] || [ "$2" != "--stdio" ]; then
  fail 90 "unexpected arguments: $*"
fi
IFS= read -r FIXTURE < "$DIR/fixture.path"
CAPTURE="$DIR/captured-client.ndjson"
: > "$CAPTURE"
exec 3< "$FIXTURE"
while IFS= read -r line <&3; do
  case "$line" in
    '')
      ;;
    '{"expect":"'*'"}')
      method=${line#'{"expect":"'}
      method=${method%'"}'}
      IFS= read -r req || fail 91 "eof waiting for method $method"
      printf '%s\n' "$req" >> "$CAPTURE"
      case "$req" in
        *"\"method\":\"$method\""*) ;;
        *)
          fail 92 "expected method $method, got: $req"
          ;;
      esac
      ;;
    '{"expectReply":'*'}')
      reply_id=${line#'{"expectReply":'}
      reply_id=${reply_id%'}'}
      IFS= read -r rep || fail 93 "eof waiting for reply id $reply_id"
      printf '%s\n' "$rep" >> "$CAPTURE"
      case "$rep" in
        *"\"id\":$reply_id,"*|*"\"id\":$reply_id}"*) ;;
        *)
          fail 94 "expected reply id $reply_id, got: $rep"
          ;;
      esac
      ;;
    '{"send":'*'}')
      payload=${line#'{"send":'}
      payload=${payload%'}'}
      printf '%s\n' "$payload"
      ;;
    '{"exit":'*'}')
      code=${line#'{"exit":'}
      code=${code%'}'}
      exit "$code"
      ;;
    *)
      fail 95 "unknown fixture directive: $line"
      ;;
  esac
done
while IFS= read -r trailing; do
  printf '%s\n' "$trailing" >> "$CAPTURE"
done

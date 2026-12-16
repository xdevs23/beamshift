# SPDX-License-Identifier: AGPL-3.0-only
if [[ "${BASH_ENV-}" == "${BASH_SOURCE[0]-}" ]]; then
  unset BASH_ENV
fi
if [[ -d "${BEAMSHIFT_BOARD_EVENTS_DIR:-/run/beamshift-board-events}" && -v ANTIGRAVITY_CSRF_TOKEN && -n "${ANTIGRAVITY_LS_ADDRESS-}" && -n "${ANTIGRAVITY_CONVERSATION_ID-}" ]]; then
  case "${ANTIGRAVITY_CONVERSATION_ID}" in
    ""|-*|_*|*[!A-Za-z0-9_-]*) ;;
    *)
      case "${ANTIGRAVITY_LS_ADDRESS}" in
        127.0.0.1:*:*|localhost:*:*|"[::1]:"*:*) ;;
        127.0.0.1:*|localhost:*|"[::1]:"*)
          case "${ANTIGRAVITY_LS_ADDRESS##*:}" in
            ""|0*|*[!0-9]*|??????*) ;;
            *)
              if (( 10#${ANTIGRAVITY_LS_ADDRESS##*:} >= 1 && 10#${ANTIGRAVITY_LS_ADDRESS##*:} <= 65535 )); then
                if [[ ! -e "${BEAMSHIFT_BOARD_EVENTS_DIR:-/run/beamshift-board-events}/agy-sessions/${ANTIGRAVITY_CONVERSATION_ID}_${ANTIGRAVITY_LS_ADDRESS##*:}.json" ]]; then
                  @notifyBin@ agy-register >/dev/null 2>&1 || true
                fi
              fi
              ;;
          esac
          ;;
      esac
      ;;
  esac
fi
:

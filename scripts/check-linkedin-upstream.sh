#!/usr/bin/env bash
# Compare the query ids of void's LinkedIn client with those mautrix-linkedin
# uses now. Exits 1 when one differs: LinkedIn changed a query and upstream
# followed. Makes no request to LinkedIn.
set -euo pipefail

cd "$(dirname "$0")/.."
ours=crates/void-linkedin/src/voyager/client.rs
url=https://raw.githubusercontent.com/mautrix/linkedin/main/pkg/linkedingo/constants.go
theirs=$(curl -fsSL --max-time 30 "$url")

status=0
compare() { # <our constant> <their constant>
  local our_id their_id
  our_id=$(sed -nE "s/^const $1: &str = \"([^\"]+)\";.*/\1/p" "$ours")
  their_id=$(sed -nE "s/^[[:space:]]*$2[[:space:]]*=[[:space:]]*\"([^\"]+)\".*/\1/p" <<<"$theirs")
  if [[ -z $our_id || -z $their_id ]]; then
    echo "?? $1: not found (ours: '${our_id}', upstream: '${their_id}')"
    status=1
  elif [[ $our_id == "$their_id" ]]; then
    echo "ok $1"
  else
    echo "!! $1: ours $our_id, upstream $their_id"
    status=1
  fi
}

compare QUERY_CONVERSATIONS graphQLQueryIDMessengerConversationsWithCursor
compare QUERY_MESSAGES_BEFORE graphQLQueryIDMessengerMessagesByAnchorTimestamp
compare QUERY_MESSAGES_PREVIOUS graphQLQueryIDMessengerMessagesByPrevCursor
exit $status

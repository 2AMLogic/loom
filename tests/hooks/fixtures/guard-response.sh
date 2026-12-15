#!/usr/bin/env bash
set -eu
response=$(jq -er '.tool_input.command')
echo "fixture diagnostic for $response" >&2
case "$response" in
  silent) ;;
  context) echo '{"hookSpecificOutput":{"additionalContext":"fixture"}}' ;;
  deny) echo '{"hookSpecificOutput":{"permissionDecision":"deny"}}' ;;
  malformed) echo 'incomplete JSON' ;;
  multiple) echo '{} {}' ;;
  whitespace) printf '\n' ;;
  error) exit 1 ;;
  *) exit 2 ;;
esac

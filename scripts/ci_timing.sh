#!/usr/bin/env bash

run_timed() {
  local label=$1
  shift
  local start=$EPOCHSECONDS
  local status=0
  "$@" || status=$?
  printf 'ci-timing label=%s elapsed=%ss status=%s\n' "$label" "$((EPOCHSECONDS - start))" "$status"
  return "$status"
}

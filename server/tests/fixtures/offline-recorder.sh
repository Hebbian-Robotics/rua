#!/bin/sh
set -eu
trap 'exit 0' INT TERM
printf 'ready\n'
while :; do sleep 0.05; done

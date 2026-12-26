#!/usr/bin/env bash
set -euo pipefail

recording_tools_work() {
  ffprobe -version >/dev/null &&
    ffmpeg -loglevel error -f lavfi -i color=size=64x64:rate=1 -frames:v 1 -c:v libx264 -f null -
}

if recording_tools_work; then
  exit 0
fi

brew update
brew install ffmpeg
# A standalone ffmpeg may shadow Homebrew or lack the matching ffprobe.
ffmpeg_bin="$(brew --prefix ffmpeg)/bin"
export PATH="$ffmpeg_bin:$PATH"
recording_tools_work
echo "$ffmpeg_bin" >>"$GITHUB_PATH"

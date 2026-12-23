#!/bin/sh
# Times machand on the example window, as its answers report it. Needs jq. Start packing-list.swift first.
set -eu
window='"window":{"title":"Packing list"}'
box='"target":{"by":"locator","name":"Headlamp"},"kind":{"action":"invoke"}'
time_it() {
  name=$1 op=$2 all=
  for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    ms=$(machand call --op "$op" | jq -e 'if .ok then .elapsed_ms else error(.error.message) end')
    all="$all $ms"
  done
  echo "$name: median $(printf '%s\n' $all | sort -n | sed -n 11p) ms in the daemon"
}
time_it 'read the window' "{\"method\":\"observe\",$window}"
time_it 'press a box' "{\"method\":\"act\",$window,$box}"
time_it 'capture the window' "{\"method\":\"capture\",$window}"
time_it 'press a box, wait for rest, read' "{\"method\":\"batch\",$window,\"steps\":[{\"step\":\"act\",$box},{\"step\":\"wait\",\"condition\":{\"kind\":\"stable\"}},{\"step\":\"observe\"}]}"

#!/bin/bash
# Runs a hand's commands on macOS, as the program of the hand's own launchd
# job: see job.rs. $1 is the job's folder.
#
# It reads a command's number from the pipe `commands`, and runs it in a
# process group of its own, over four pipes the hand has made: `N.in` holds a
# script (the environment, the directory, the command), `N.out` and `N.err`
# take its output, and `N.st` is told `pid P`, `open` and `exit CODE`. The
# hand's end closes `commands`, which ends this.
run() {
  set +m
  exec 4>"$1.st" 5<"$1.in" >"$1.out" 2>"$1.err" </dev/null || exit
  echo open >&4
  eval "$(/bin/cat <&5)"
}

cd "$1" && exec 3<commands || exit 1
set -m
while IFS= read -r n <&3; do
  run "$n" 3<&- &
  echo "pid $!" >"$n.st"
done

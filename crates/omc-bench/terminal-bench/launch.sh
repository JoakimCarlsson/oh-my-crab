#!/bin/bash
# launch.sh PASS [CONTENDER...]
#   Starts one Harbor job per contender (off, standard, high, max by default), side by side
#   with one trial at a time each, over the tasks in tasks.txt beside this script (or the file
#   CRAB_TBENCH_TASKS names), named
#   <contender>-p<PASS>. PASS may carry a letter, such as 2b, to re-run failed trials.
#   Jobs and their logs (<name>.out) go to $CRAB_TBENCH_DIR/jobs, ~/.cache/crab-tbench/jobs
#   when unset; CRAB_TBENCH_BINARY names the crab binary, as crab_agent.py reads it.
#   Prints the job names. Exits 0 once every job has started, 2 without a PASS.
here=$(cd "$(dirname "$0")" && pwd)
work=${CRAB_TBENCH_DIR:-$HOME/.cache/crab-tbench}
export PATH=$HOME/.local/bin:$PATH PYTHONPATH=$here${PYTHONPATH:+:$PYTHONPATH}
export CRAB_TBENCH_DIR=$work
pass=$1
if [[ -z $pass ]]; then
  echo "usage: launch.sh PASS [CONTENDER...]" >&2
  exit 2
fi
shift
contenders=${*:-off standard high max}
filters=()
while read -r task; do
  [[ -z $task || $task == \#* ]] || filters+=(-i "terminal-bench/$task")
done < "${CRAB_TBENCH_TASKS:-$here/tasks.txt}"
mkdir -p "$work/jobs"
cd "$work" || exit 1
for fusion in $contenders; do
  name=$fusion-p$pass
  nohup harbor run -d terminal-bench/terminal-bench-2-1 "${filters[@]}" \
    -a crab_agent:CrabAgent --ak "fusion=$fusion" -o jobs --job-name "$name" \
    -n 1 -y -q > "jobs/$name.out" 2>&1 &
  echo "$name"
done

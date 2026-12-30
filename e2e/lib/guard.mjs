// Cleans up when this process ends without doing so itself, even by SIGKILL.
//
// A small shell process reads from a pipe which processes and folders are ours. The system closes
// that pipe when we end, however that happens, and then the shell kills and deletes what is left.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

const SCRIPT = `live=" "
while read -r event value; do
  case "$event" in
    start) live="$live$value " ;;
    end) live="\${live%% $value *} \${live#* $value }" ;;
    folder) set -- "$@" "$value" ;;
  esac
done
for pid in $live; do kill -9 "$pid" 2>/dev/null; done
rm -rf "$@"`;

let input;
function tell(event, value) {
  if (!input) {
    // Its own process group, so that Ctrl+C reaches us but not the guard.
    const shell = spawn('/bin/sh', ['-c', SCRIPT], { stdio: ['pipe', 'ignore', 'ignore'], detached: true });
    shell.unref();
    shell.stdin.unref();
    shell.stdin.on('error', () => {});
    input = shell.stdin;
  }
  input.write(`${event} ${value}\n`);
}

/** Kills a child process when this process ends, unless it has ended before. */
export function killAtEnd(child) {
  if (!child.pid) return;
  tell('start', child.pid);
  child.once('exit', () => tell('end', child.pid));
}

/** Deletes a folder when this process ends. */
export function removeAtEnd(folder) {
  tell('folder', path.resolve(folder));
}

/**
 * Makes a folder for the scratch files of this process, which is deleted when it ends. If somebody
 * kills the guard as well, the next process that asks for a folder in the same place clears up.
 */
export function scratchFolder(parent) {
  fs.mkdirSync(parent, { recursive: true });
  for (const name of fs.readdirSync(parent)) {
    if (!isRunning(Number(name))) fs.rmSync(path.join(parent, name), { recursive: true, force: true });
  }
  const folder = path.resolve(parent, String(process.pid));
  removeAtEnd(folder);
  fs.mkdirSync(folder, { recursive: true });
  return folder;
}

/** Whether there is a process with this number. */
export function isRunning(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error.code === 'EPERM';
  }
}

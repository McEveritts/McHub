// Entry point McHub starts.
"use strict";

// Exit as soon as stdin closes, so the helper never outlives the McHub process
// that holds the other end of the pipe.
process.stdin.on("end", () => process.exit(0));
process.stdin.on("error", () => process.exit(0));
process.stdin.resume();

// McHub runs this with --jitless, which removes WebAssembly. Node's built-in
// fetch() then fails to load its parser, and on Node 22 that failure would end
// the process. Nothing here uses fetch(), so only that one error is ignored.
process.on("unhandledRejection", (reason) => {
  if (reason instanceof ReferenceError && /\bWebAssembly\b/.test(reason.message)) return;
  throw reason;
});

require("./main.cjs");

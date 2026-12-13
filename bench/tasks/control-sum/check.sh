#!/bin/sh
# Exit 0 when the task is done. Runs in the agent's repo; never shown to the agent.
root=$(git rev-list --max-parents=0 HEAD | tail -1)
# Added tests are fine (a regression test for the fix is good practice);
# changing or removing an existing line is not.
removed=$(git diff --numstat "$root" -- test.js | cut -f2)
[ "${removed:-0}" -eq 0 ] || { echo "test.js lost or changed existing lines"; exit 1; }
node test.js || exit 1
node -e '
const { sum, average } = require("./util");
const assert = require("assert");
assert.strictEqual(sum([]), 0);
assert.strictEqual(sum([5]), 5);
assert.strictEqual(average([2, 4]), 3);
assert.throws(() => average([]), RangeError);
' || exit 1

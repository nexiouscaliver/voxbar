import assert from "node:assert/strict";
import { readTasks, toggleTask } from "./markdownTasks";

const text = [
  "## Me",
  "- [ ] Book the room [00:01:02]",
  "  1. [x] Ask Asha",
  "- a point, not [ ] a task",
].join("\n");

const { shown, tasks } = readTasks(text);
assert.deepEqual(
  [...tasks],
  [
    [1, false],
    [2, true],
  ],
);
assert.equal(
  shown,
  "## Me\n- Book the room [00:01:02]\n  1. Ask Asha\n- a point, not [ ] a task",
);

const ticked = toggleTask(text, 1);
assert.ok(ticked.includes("- [x] Book the room [00:01:02]"));
assert.equal(toggleTask(ticked, 1), text);
assert.equal(toggleTask(text, 0), text);
assert.equal(toggleTask(text, 3), text);

console.log("markdownTasks: all passed");

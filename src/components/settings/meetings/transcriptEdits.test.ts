import assert from "node:assert/strict";
import type { TranscriptLine } from "@/bindings";
import {
  countMatches,
  joinUp,
  mergeSpeakers,
  newSpeaker,
  removeAfter,
  removeBefore,
  replaceAll,
  setSpeaker,
  setText,
  speakers,
  splitLine,
} from "./transcriptEdits";

const line = (
  speaker: string,
  start_ms: number,
  text: string,
): TranscriptLine => ({ speaker, start_ms, end_ms: start_ms + 1000, text });

const lines = [
  line("s1", 0, "Ask Ram about the Program."),
  line("me", 1000, "ram said yes"),
  line("s2", 2000, "Bye"),
];
const texts = (list: TranscriptLine[]) => list.map((l) => l.text);

assert.deepEqual(texts(setText(lines, 1, " Yes. ")), [
  lines[0].text,
  "Yes.",
  "Bye",
]);
assert.equal(setText(lines, 1, "  ").length, 2, "clearing a line removes it");
assert.equal(setSpeaker(lines, 2, "s1")[2].speaker, "s1");
assert.equal(lines[2].speaker, "s2", "the old list is untouched, for undo");
assert.deepEqual(texts(removeAfter(lines, 0)), [lines[0].text]);
assert.deepEqual(texts(removeBefore(lines, 2)), ["Bye"]);

const joined = joinUp(lines, 1);
assert.equal(joined.length, 2);
assert.deepEqual(joined[0], {
  speaker: "s1",
  start_ms: 0,
  end_ms: 2000,
  text: "Ask Ram about the Program. ram said yes",
});
assert.equal(joinUp(lines, 0), lines);

const split = splitLine([line("s1", 0, "Hello there")], 0, 5);
assert.deepEqual(texts(split), ["Hello", "there"]);
assert.equal(split[0].end_ms, split[1].start_ms);
assert.ok(split[1].start_ms > 0 && split[1].start_ms < 1000);
assert.equal(splitLine(lines, 2, 0), lines, "nothing to split off");

assert.deepEqual(
  speakers(mergeSpeakers(lines, "s2", "s1")).map((s) => [s.key, s.lines, s.ms]),
  [
    ["s1", 2, 2000],
    ["me", 1, 1000],
  ],
);

// Whole words, any case, and `$&` is not special.
assert.equal(countMatches(lines, "ram"), 2);
assert.deepEqual(texts(replaceAll(lines, "ram", "$& Rao")), [
  "Ask $& Rao about the Program.",
  "$& Rao said yes",
  "Bye",
]);
assert.equal(replaceAll(lines, "bye", "").length, 2);
assert.equal(countMatches(lines, " "), 0);
assert.equal(
  replaceAll([line("s1", 0, "C++ rocks")], "c++", "Rust")[0].text,
  "Rust rocks",
);
assert.equal(
  replaceAll([line("s1", 0, "वह राम है")], "राम", "श्याम")[0].text,
  "वह श्याम है",
);

assert.equal(newSpeaker(lines, { s3: "Old" }), "s4");
console.log("transcriptEdits tests passed");

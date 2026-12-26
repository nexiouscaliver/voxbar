import assert from "node:assert/strict";
import { formatClock, meterPercent, speakerLabel } from "./meetingFormat";

assert.equal(formatClock(0), "0:00");
assert.equal(formatClock(125_900), "2:05");
assert.equal(formatClock(3_725_000), "1:02:05");

assert.equal(meterPercent(0), 0);
assert.equal(meterPercent(1), 100);
assert.ok(meterPercent(0.05) > 40, "ordinary speech must be visible");

const meeting = { speaker_names: { s1: "Priya" } };
assert.equal(speakerLabel(meeting, "s1"), "Priya");
assert.deepEqual(speakerLabel(meeting, "s2"), {
  key: "meetings.speaker.numbered",
  number: 2,
});
assert.deepEqual(speakerLabel(null, "me"), { key: "meetings.speaker.me" });
assert.deepEqual(speakerLabel(null, "others"), {
  key: "meetings.speaker.others",
});

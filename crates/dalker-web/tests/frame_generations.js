// Tests web-ui/frame-generations.js. Run by viewer_js.rs, or: node <this file>
const test = require("node:test");
const assert = require("node:assert");
const { FrameGenerations } = require("../../../web-ui/frame-generations.js");

test("the new monitor counts only once its picture is on the screen", () => {
  const g = new FrameGenerations();
  g.announce(0, 1000, 0);
  assert.equal(g.current(0), null, "announced, no picture yet");
  g.present(1000, 10);
  assert.equal(g.current(10), 0);

  // The message for B overtakes its picture, which takes seconds to appear.
  g.announce(1, 5000, 20);
  assert.equal(g.current(20), 0);
  g.present(4000, 30); // still A
  assert.equal(g.current(5000), 0, "a click now still aims at A");
  g.present(5000, 5010);
  assert.equal(g.current(5010), 1);
});

test("the picture can come before the message", () => {
  const g = new FrameGenerations();
  g.announce(0, 1000, 0);
  g.present(1000, 0);
  g.present(5000, 10);
  assert.equal(g.current(10), 0);
  g.announce(1, 5000, 20);
  assert.equal(g.current(20), 1);
});

test("lost pictures: a later one of the same monitor counts", () => {
  const g = new FrameGenerations();
  g.announce(0, 1000, 0);
  g.present(1500, 0);
  assert.equal(g.current(0), 0);
  g.announce(1, 5000, 10);
  g.announce(2, 9000, 20);
  g.present(8999, 30);
  assert.equal(g.current(30), 1);
  g.present(9500, 40);
  assert.equal(g.current(40), 2);
});

test("timestamps wrap around", () => {
  const g = new FrameGenerations();
  g.announce(0, 0xfffff000, 0);
  g.present(0xfffff000, 0);
  g.announce(1, 0x10, 10);
  g.present(0xfffffff0, 20);
  assert.equal(g.current(20), 0);
  g.present(0x20, 30);
  assert.equal(g.current(30), 1);
  // A page hidden for hours: the next picture is more than half the range ahead.
  g.announce(2, 0x100, 40);
  g.present(0x90000000, 7 * 3600 * 1000);
  assert.equal(g.current(7 * 3600 * 1000), 2);
});

test("elapsed time cannot confirm a monitor without timestamps", () => {
  const g = new FrameGenerations();
  g.present(undefined, 0);
  g.announce(0, 1000, 0);
  assert.equal(g.current(10000), null);
  g.confirm(g.pendingConfirmation());
  assert.equal(g.current(10000), 0);
  g.announce(1, 2000, 11000);
  assert.equal(g.current(12000), null);
  g.present(undefined, 13000);
  assert.equal(g.current(21000), null);
  g.confirm(g.pendingConfirmation());
  assert.equal(g.current(21000), 1);
});

test("confirmation is tied to one announcement and stream", () => {
  const g = new FrameGenerations();
  g.present(undefined, 0);
  g.announce(1, 1000, 0);
  const old = g.pendingConfirmation();
  g.announce(2, 2000, 10);
  g.confirm(old);
  assert.equal(g.current(20), null);
  const pending = g.pendingConfirmation();
  g.reset();
  g.present(undefined, 30);
  g.announce(2, 2000, 30);
  g.confirm(pending);
  assert.equal(g.current(40), null);
  g.present(2000, 50);
  assert.equal(g.current(50), 2);
  assert.equal(g.pendingConfirmation(), null);
});

test("a new stream starts from nothing", () => {
  const g = new FrameGenerations();
  g.announce(4, 1000, 0);
  g.present(1000, 0);
  assert.equal(g.current(0), 4);
  g.reset();
  assert.equal(g.current(0), null);
});

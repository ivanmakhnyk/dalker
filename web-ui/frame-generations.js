"use strict";

// Which monitor the picture on the screen shows. The host counts monitor switches
// (generations) and says over the data channel which RTP timestamp a generation's first
// picture has. That message can overtake the picture, so a generation counts as shown only
// once a picture with that timestamp or a later one is presented (the first can get lost).
class FrameGenerations {
  constructor() { this.reset(); }

  // A new stream: nothing is shown yet.
  reset() {
    this.shown = null;
    this.waiting = []; // announced, not presented yet: { generation, rtp, at }
    this.last = null; // the last picture presented: { rtp, at }
    // Stays so where the browser never says that a picture was presented.
    this.untimed = typeof HTMLVideoElement !== "undefined" && !("requestVideoFrameCallback" in HTMLVideoElement.prototype);
  }

  // The host's `monitor_frame` message. `now` is in milliseconds, as everywhere here.
  announce(generation, rtp, now) {
    if (!Number.isSafeInteger(generation) || !Number.isSafeInteger(rtp)) return;
    this.waiting.push({ generation, rtp, at: now });
  }

  // A picture is on the screen. `rtp` is its RTP timestamp, undefined in browsers that don't
  // tell it (or don't tell when pictures are presented).
  present(rtp, now) {
    this.untimed = !Number.isSafeInteger(rtp);
    if (!this.untimed) this.last = { rtp, at: now };
  }

  // Untimed frames cannot prove which monitor is visible. Only an explicit
  // acknowledgement of the latest announcement can unlock the pointer.
  pendingConfirmation() {
    return this.untimed && this.waiting.length ? this.waiting[this.waiting.length - 1] : null;
  }

  confirm(announcement) {
    if (!announcement || announcement !== this.pendingConfirmation()) return;
    this.shown = announcement.generation;
    this.waiting = [];
  }

  // No pointer input while the monitor is unknown.
  current(now) {
    if (this.pendingConfirmation()) return null;
    while (this.waiting.length && this.reached(this.waiting[0], now)) {
      this.shown = this.waiting.shift().generation;
    }
    return this.shown;
  }

  reached(w, now) {
    if (!this.last) return false;
    // RTP timestamps wrap around at 32 bits, so "later" means less than half the range ahead.
    // A hidden page can miss pictures for longer than that (6.6 hours).
    return ((this.last.rtp - w.rtp) | 0) >= 0 || this.last.at - w.at >= FrameGenerations.SURELY_SHOWN;
  }
}
FrameGenerations.SURELY_SHOWN = 3600 * 1000;

if (typeof module !== "undefined") module.exports = { FrameGenerations };

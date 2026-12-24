// Hands every block of the received track to the page, from the first one on: a block without input is
// silence, not time that never passed.
registerProcessor('tap', class extends AudioWorkletProcessor {
  process([input]) {
    if (input.length) {
      this.started = true;
      this.port.postMessage([input[0].slice(), (input[1] ?? input[0]).slice()]);
    } else if (this.started) {
      this.port.postMessage([new Float32Array(128), new Float32Array(128)]);
    }
    return true;
  }
});

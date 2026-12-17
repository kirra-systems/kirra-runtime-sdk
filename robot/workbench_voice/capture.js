// The browser resamples its device into the 16 kHz AudioContext. Batch samples
// to avoid waking the UI thread once per 128-frame render quantum.
class Capture extends AudioWorkletProcessor {
  constructor() {
    super();
    this.samples = new Float32Array(1024);
    this.count = 0;
  }
  process(inputs) {
    const mono = inputs[0][0];
    if (mono) for (const sample of mono) {
      this.samples[this.count++] = sample;
      if (this.count === this.samples.length) {
        this.port.postMessage(this.samples, [this.samples.buffer]);
        this.samples = new Float32Array(1024);
        this.count = 0;
      }
    }
    return true;
  }
}
registerProcessor('kirra-capture', Capture);

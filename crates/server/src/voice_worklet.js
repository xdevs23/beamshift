// SPDX-License-Identifier: AGPL-3.0-only

const TARGET_RATE = 16000;
const CHUNK_SAMPLES = 512;
const CUTOFF_FRACTION_OF_TARGET = 0.45;
const LEVEL_SMOOTHING = 0.8;

class VoiceCaptureProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.step = sampleRate / TARGET_RATE;
    this.lowpassCoefficient =
      this.step > 1
        ? 1 - Math.exp((-2 * Math.PI * CUTOFF_FRACTION_OF_TARGET * TARGET_RATE) / sampleRate)
        : 1;
    this.firstStage = 0;
    this.secondStage = 0;
    this.previous = 0;
    this.position = 0;
    this.filtered = new Float32Array(128);
    this.chunk = new Int16Array(CHUNK_SAMPLES);
    this.filled = 0;
    this.sum = 0;
    this.sumOfSquares = 0;
    this.level = 0;
  }

  process(inputs) {
    const channel = inputs[0]?.[0];
    if (channel && channel.length > 0) {
      this.resample(this.lowpass(channel), channel.length);
    }
    return true;
  }

  lowpass(channel) {
    if (this.filtered.length < channel.length) {
      this.filtered = new Float32Array(channel.length);
    }
    const coefficient = this.lowpassCoefficient;
    for (let index = 0; index < channel.length; index += 1) {
      this.firstStage += coefficient * (channel[index] - this.firstStage);
      this.secondStage += coefficient * (this.firstStage - this.secondStage);
      this.filtered[index] = this.secondStage;
    }
    return this.filtered;
  }

  resample(filtered, length) {
    while (this.position < length - 1) {
      const base = Math.floor(this.position);
      const fraction = this.position - base;
      const left = base < 0 ? this.previous : filtered[base];
      const right = filtered[base + 1];
      this.emit(left + (right - left) * fraction);
      this.position += this.step;
    }
    this.position -= length;
    this.previous = filtered[length - 1];
  }

  emit(sample) {
    const clamped = Math.max(-1, Math.min(1, sample));
    this.chunk[this.filled] = Math.round(clamped < 0 ? clamped * 32768 : clamped * 32767);
    this.sum += clamped;
    this.sumOfSquares += clamped * clamped;
    this.filled += 1;
    if (this.filled === CHUNK_SAMPLES) {
      this.flush();
    }
  }

  flush() {
    const mean = this.sum / CHUNK_SAMPLES;
    const rms = Math.sqrt(Math.max(0, this.sumOfSquares / CHUNK_SAMPLES - mean * mean));
    this.level = Math.min(1, this.level * LEVEL_SMOOTHING + rms * (1 - LEVEL_SMOOTHING));
    const out = this.chunk;
    this.port.postMessage({ pcm: out.buffer, level: this.level }, [out.buffer]);
    this.chunk = new Int16Array(CHUNK_SAMPLES);
    this.filled = 0;
    this.sum = 0;
    this.sumOfSquares = 0;
  }
}

registerProcessor("voice-capture", VoiceCaptureProcessor);

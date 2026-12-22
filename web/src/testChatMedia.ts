import type { TestChatAttachment } from './api';

export type TestMedia = {
  label: string;
  parts: TestChatAttachment[];
  timing?: string;
};

const mib = 1024 * 1024;
function dataUrl(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result));
    reader.onerror = () => reject(new Error('无法读取附件。'));
    reader.readAsDataURL(blob);
  });
}

// Normalize browser-decoded tracks to a small mono PCM WAV.
async function soundtrack(file: File): Promise<TestChatAttachment> {
  const context = new OfflineAudioContext(1, 1, 16000);
  const audio = await context.decodeAudioData(await file.arrayBuffer());
  if (audio.duration > 61 || !audio.length) throw new Error('音轨长度无效。');
  const size = audio.length * 2;
  const buffer = new ArrayBuffer(44 + size);
  const view = new DataView(buffer);
  const tag = (at: number, text: string) =>
    new Uint8Array(buffer, at, 4).set(new TextEncoder().encode(text));
  tag(0, 'RIFF');
  view.setUint32(4, size + 36, true);
  tag(8, 'WAVE');
  tag(12, 'fmt ');
  view.setUint32(16, 16, true);
  view.setUint16(20, 1, true);
  view.setUint16(22, 1, true);
  view.setUint32(24, audio.sampleRate, true);
  view.setUint32(28, audio.sampleRate * 2, true);
  view.setUint16(32, 2, true);
  view.setUint16(34, 16, true);
  tag(36, 'data');
  view.setUint32(40, size, true);
  const channels = Array.from({ length: audio.numberOfChannels }, (_, i) =>
    audio.getChannelData(i),
  );
  for (let i = 0; i < audio.length; i++) {
    let sample = 0;
    for (const channel of channels) sample += channel[i];
    view.setInt16(
      44 + i * 2,
      Math.round(Math.max(-1, Math.min(1, sample / channels.length)) * 32767),
      true,
    );
  }
  return {
    type: 'input_audio',
    audio_url: await dataUrl(new Blob([buffer], { type: 'audio/wav' })),
  };
}

async function videoParts(file: File, signal: AbortSignal): Promise<TestMedia> {
  const url = URL.createObjectURL(file);
  const video = document.createElement('video');
  video.muted = true;
  video.playsInline = true;
  video.preload = 'auto';
  const wait = (name: string, run: () => void) =>
    new Promise<void>((resolve, reject) => {
      const clean = () => {
        clearTimeout(timer);
        video.removeEventListener(name, done);
        video.removeEventListener('error', fail);
        signal.removeEventListener('abort', fail);
      };
      const done = () => {
        clean();
        resolve();
      };
      const fail = () => {
        clean();
        reject(new Error('浏览器无法读取该视频，请换用短 MP4 或 WebM。'));
      };
      const timer = setTimeout(fail, 10000);
      video.addEventListener(name, done);
      video.addEventListener('error', fail);
      signal.addEventListener('abort', fail);
      if (signal.aborted) fail();
      else run();
    });
  try {
    await wait('loadeddata', () => {
      video.src = url;
    });
    if (!video.videoWidth || !video.videoHeight)
      throw new Error('浏览器无法解码视频画面，请使用 H.264 MP4 或 WebM。');
    if (!Number.isFinite(video.duration) || video.duration <= 0 || video.duration > 60) {
      throw new Error('请选择时长不超过 60 秒的视频。');
    }
    const canvas = document.createElement('canvas');
    const scale = Math.min(1, 768 / Math.max(video.videoWidth, video.videoHeight));
    canvas.width = Math.max(1, Math.round(video.videoWidth * scale));
    canvas.height = Math.max(1, Math.round(video.videoHeight * scale));
    const ctx = canvas.getContext('2d');
    if (!ctx) throw new Error('浏览器无法提取视频画面。');
    const parts: TestChatAttachment[] = [];
    const times: string[] = [];
    const count = Math.min(6, Math.ceil(video.duration * 2));
    for (let i = 0; i < count; i++) {
      const time = (video.duration * (i + 0.5)) / count;
      await wait('seeked', () => {
        video.currentTime = time;
      });
      ctx.drawImage(video, 0, 0, canvas.width, canvas.height);
      times.push(time.toFixed(2));
      parts.push({ type: 'input_image', image_url: canvas.toDataURL('image/jpeg', 0.84) });
    }
    signal.throwIfAborted();
    const track = await soundtrack(file).catch(() => null);
    if (track) parts.push(track);
    return {
      parts,
      label: file.name + ' · ' + count + ' 帧 · ' + (track ? '含音轨' : '无可解码音轨，仅发送画面'),
      timing: '视频采样时间（秒） ' + times.join('、'),
    };
  } finally {
    video.removeAttribute('src');
    video.load();
    URL.revokeObjectURL(url);
  }
}
export async function testMedia(file: File, signal: AbortSignal): Promise<TestMedia> {
  if (!file.size || file.size > 16 * mib) throw new Error('请选择非空且不超过 16 MiB 的附件。');
  if (file.type.startsWith('video/')) return videoParts(file, signal);
  if (file.type.startsWith('audio/'))
    return { label: file.name, parts: [{ type: 'input_audio', audio_url: await dataUrl(file) }] };
  if (!['image/png', 'image/jpeg', 'image/webp'].includes(file.type) || file.size > 4 * mib)
    throw new Error('图片仅支持 4 MiB 以内的 PNG、JPEG 或 WebP。');
  return { label: file.name, parts: [{ type: 'input_image', image_url: await dataUrl(file) }] };
}

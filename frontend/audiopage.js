// 音频页：占位框架。功能规划（引擎后续接入，全部在本机运行）：
//   音频转文字（Whisper 类）/ 文字转语音 / 声音克隆 / 人声分离 / 降噪
'use strict';

const AUDIO_FEATURES = [
  {
    id: 'stt',
    name: '音频转文字',
    desc: '把录音、会议、视频里说的话转成文字，可导出 Markdown / JSON。',
    icon: '<path d="M12 2a3 3 0 0 0-3 3v6a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3z"/><path d="M19 10v1a7 7 0 0 1-14 0v-1"/><path d="M12 18v4M8 22h8"/>',
  },
  {
    id: 'tts',
    name: '文字转语音',
    desc: '把文字读出来：多种音色、语速可调，导出 WAV / MP3。',
    icon: '<path d="M11 5 6 9H2v6h4l5 4V5z"/><path d="M15.5 8.5a5 5 0 0 1 0 7"/><path d="M18.5 5.5a9 9 0 0 1 0 13"/>',
  },
  {
    id: 'clone',
    name: '声音克隆',
    desc: '用一小段样本声音克隆音色，再用这个音色读任意文字。',
    icon: '<path d="M12 2a3 3 0 0 0-3 3v6a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3z"/><path d="M4 19c1.5-2.5 4.5-4 8-4s6.5 1.5 8 4"/><circle cx="12" cy="19" r="1.5"/>',
  },
  {
    id: 'separate',
    name: '人声分离',
    desc: '把歌曲里的人声和伴奏分开，提取纯人声或纯伴奏。',
    icon: '<path d="M4 20V10M8 20V4M12 20v-8M16 20V6M20 20v-6"/>',
  },
  {
    id: 'denoise',
    name: '降噪',
    desc: '去掉录音里的环境噪声、电流声，人声更干净。',
    icon: '<path d="M3 12h3l2-4 3 8 3-6 2 2h5"/><circle cx="12" cy="12" r="9.5"/>',
  },
];

function pageAudio() {
  const cards = AUDIO_FEATURES.map(
    (f) => `<section class="card stack" style="gap:10px" aria-label="${esc(f.name)}">
      <div class="row" style="gap:10px;align-items:center">
        <svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" style="flex:0 0 auto;color:var(--clay-ink)">${f.icon}</svg>
        <b style="font-size:15px">${esc(f.name)}</b>
        <span class="tag" style="margin-left:auto">待接入</span>
      </div>
      <div style="font-size:13px;color:var(--text-2);line-height:1.7">${esc(f.desc)}</div>
      <button class="btn block" disabled>等待引擎接入</button>
    </section>`,
  ).join('');
  return `<div class="page">
    <div class="page-head"><h1>音频</h1></div>
    <div class="notice" style="margin-bottom:14px"><div><b>音频引擎还没接入</b><p>这一页是功能占位：音频转文字、文字转语音、声音克隆、人声分离、降噪都会在本机运行，不上传任何声音。引擎接好后，每个功能会在这里变成可用的工具。</p></div></div>
    <div class="list" style="display:grid;grid-template-columns:repeat(auto-fill,minmax(280px,1fr));gap:12px;background:none;border:0">${cards}</div>
  </div>`;
}
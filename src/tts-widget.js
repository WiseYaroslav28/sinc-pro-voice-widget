// tts-widget.js
// Единый компонент виджета TTS для главного окна и плавающего виджета

window.renderTtsWidget = function(container, isMain = false) {
  // Базовая HTML структура виджета
  container.innerHTML = `
    <style>
      #tts-speed-slider, #tts-volume-slider {
        -webkit-appearance: none;
        background: #3a3545;
        border-radius: 2px;
        outline: none;
      }
      #tts-speed-slider::-webkit-slider-thumb, #tts-volume-slider::-webkit-slider-thumb {
        -webkit-appearance: none;
        width: 10px;
        height: 10px;
        border-radius: 50%;
        background: #8e52ff;
        cursor: pointer;
        box-shadow: 0 0 6px rgba(142,82,255,0.6);
      }
      #tts-play-stop-wrapper {
        position: relative;
        width: 36px;
        height: 36px;
        flex-shrink: 0;
      }
      #tts-play-stop-wrapper::after {
        content: '';
        position: absolute;
        left: 36px;
        top: 0;
        width: 34px;
        height: 100%;
        background: transparent;
        z-index: 5;
      }
      .stop-btn-container {
        position: absolute;
        left: 40px;
        top: 50%;
        transform: translateY(-50%) translateX(-10px);
        width: 28px;
        height: 28px;
        opacity: 0;
        pointer-events: none;
        transition: all 0.3s cubic-bezier(0.4, 0, 0.2, 1);
        z-index: 10;
        display: flex;
        align-items: center;
        justify-content: center;
      }
      #tts-play-stop-wrapper.can-stop:hover .stop-btn-container {
        opacity: 1;
        transform: translateY(-50%) translateX(0);
        pointer-events: auto;
      }
      #tts-widget-stop:hover {
        background: #3a3545 !important;
        border-color: #ff5c5c !important;
        color: #ff5c5c !important;
        box-shadow: 0 0 10px rgba(255, 92, 92, 0.6) !important;
        text-shadow: 0 0 6px rgba(255, 92, 92, 0.8);
      }
      /* Экономная GPU-анимация пульсации: статичный box-shadow + анимация только transform/opacity (0 Repaint на CPU/GPU) */
      .play-pulse {
        box-shadow: 0 0 16px rgba(142,82,255,0.75) !important;
      }
      @media (prefers-reduced-motion: no-preference) {
        .play-pulse {
          animation: play-pulse-glow 1.8s ease-in-out infinite;
        }
      }
      @keyframes play-pulse-glow {
        0%, 100% { transform: scale(1); }
        50%       { transform: scale(1.06); }
      }
      .pause-pulse {
        box-shadow: 0 0 16px rgba(255,209,102,0.8) !important;
      }
      @media (prefers-reduced-motion: no-preference) {
        .pause-pulse {
          animation: pause-pulse-glow 1.8s ease-in-out infinite;
        }
      }
      @keyframes pause-pulse-glow {
        0%, 100% { transform: scale(1); }
        50%       { transform: scale(1.06); }
      }
      .prebuffer-pulse {
        background-color: #2563eb !important;
        box-shadow: 0 0 14px rgba(37, 99, 235, 0.85), 0 0 6px rgba(123, 214, 209, 0.65) !important;
      }
      @media (prefers-reduced-motion: no-preference) {
        .prebuffer-pulse {
          animation: prebuffer-blink-glow 0.9s ease-in-out infinite !important;
        }
      }
      @keyframes prebuffer-blink-glow {
        0%, 100% {
          transform: scale(1);
          opacity: 1;
        }
        50% {
          transform: scale(0.92);
          opacity: 0.55;
        }
      }
      #tts-widget-pause-badge.badge-pulse {
        box-shadow: 0 0 8px rgba(255,209,102,0.9);
      }
      @media (prefers-reduced-motion: no-preference) {
        #tts-widget-pause-badge.badge-pulse {
          animation: badge-glow 1.5s ease-in-out infinite;
        }
      }
      @keyframes badge-glow {
        0%, 100% { transform: scale(1); }
        50%       { transform: scale(1.12); }
      }
    </style>
    <div class="flex items-center py-2 gap-1 h-[52px] w-fit" style="${isMain ? 'padding-left: 20px; padding-right: 20px;' : 'padding-left: 14px; padding-right: 14px;'}" data-sinc-drag-region>
      
      <!-- Drag Handle -->
      ${isMain ? '' : `
      <div class="flex items-center justify-center w-7 h-7 cursor-move opacity-30 hover:opacity-100 text-[#ccc3d8]" id="tts-widget-drag" title="Перетащить виджет" data-sinc-drag-region>
        <span class="material-symbols-outlined text-[18px]" style="pointer-events: none;">drag_indicator</span>
      </div>
      <div class="w-px h-5 bg-[#4a4455]/30 mx-1 flex-shrink-0" data-sinc-drag-region></div>
      `}

      <!-- ▶ Play/Pause + Hover Stop (в начале) -->
      <div class="relative flex-shrink-0" id="tts-play-stop-wrapper" style="width: 36px; height: 36px;">
        <div class="relative w-9 h-9 flex-shrink-0" id="tts-widget-play-container">
          <button class="flex items-center justify-center w-9 h-9 rounded-full bg-[#8e52ff] text-white hover:bg-[#a377ff] transition-all active:scale-95 shadow-[0_0_12px_rgba(142,82,255,0.4)] flex-shrink-0 cursor-pointer border-0 outline-none"
                  id="tts-widget-play" title="Озвучить / Пауза">
            <span class="material-symbols-outlined text-[20px]" id="tts-widget-play-icon" style="font-variation-settings:'FILL' 1;">play_arrow</span>
          </button>
          <!-- SVG Двойной прогресс-бар вокруг кнопки (внутренний бирюзовый — озвучено, внешний тёмно-синий — предзагружено в буфер) -->
          <svg class="pointer-events-none -rotate-90 z-10" style="position: absolute; top: -3px; left: -3px; width: 42px; height: 42px;" viewBox="0 0 42 42">
            <!-- Внешнее кольцо (буфер предзагрузки — тёмно-синий) -->
            <circle cx="21" cy="21" r="19.5" fill="none" stroke="rgba(30, 58, 138, 0.32)" stroke-width="2.4"/>
            <circle id="tts-widget-progress-buffered" cx="21" cy="21" r="19.5" fill="none" stroke="#2563eb" stroke-width="2.6" 
                    stroke-dasharray="122.52" stroke-dashoffset="122.52" stroke-linecap="round"
                    style="transition: stroke-dashoffset 0.22s ease-out; filter: drop-shadow(0 0 3px rgba(37, 99, 235, 0.85));"/>
            <!-- Внутреннее кольцо (проигранная часть — бирюзовый + подложка буфера) -->
            <circle cx="21" cy="21" r="16.8" fill="none" stroke="rgba(255,255,255,0.08)" stroke-width="2.2"/>
            <circle id="tts-widget-progress-buffered-inner" cx="21" cy="21" r="16.8" fill="none" stroke="rgba(29, 78, 216, 0.65)" stroke-width="2.2" 
                    stroke-dasharray="105.56" stroke-dashoffset="105.56" stroke-linecap="round"
                    style="transition: stroke-dashoffset 0.22s ease-out;"/>
            <circle id="tts-widget-progress-played" cx="21" cy="21" r="16.8" fill="none" stroke="#7bd6d1" stroke-width="2.4" 
                    stroke-dasharray="105.56" stroke-dashoffset="105.56" stroke-linecap="round"
                    style="transition: stroke-dashoffset 0.15s linear;"/>
          </svg>
        </div>

        <div class="stop-btn-container flex items-center justify-center" style="opacity: 0; pointer-events: none; position: absolute; left: 40px; top: 50%; transform: translateY(-50%) translateX(-10px); width: 28px; height: 28px; transition: all 0.3s cubic-bezier(0.4, 0, 0.2, 1); z-index: 10;">
          <button class="flex items-center justify-center w-7 h-7 bg-[#2a292f] text-[#ccc3d8] rounded-md shadow-lg border border-[#4a4455]/30 hover:bg-[#3a3545] hover:border-[#ff5c5c]/50 hover:text-[#ff5c5c] cursor-pointer transition-all z-50 p-0 outline-none" id="tts-widget-stop" title="Остановить (сброс в начало)">
            <span class="material-symbols-outlined text-[16px]">stop</span>
          </button>
        </div>
      </div>

      <!-- Вся остальная часть, которая в плавающем виджете скрывается при hover-collapsed -->
      <div class="flex items-center gap-0.5 tts-extra-content" data-sinc-drag-region>
        <div class="w-px h-5 bg-[#4a4455]/30 mx-1 flex-shrink-0" data-sinc-drag-region></div>

        <!-- 🗣️ Голос -->
        <div class="relative w-[134px] flex-shrink-0" id="tts-voice-wrapper">
          <button class="bg-transparent text-[#e4e1e9] border-none flex items-center justify-center gap-1 px-2 py-1 rounded-full text-[11px] cursor-pointer transition-all hover:bg-[#3a3545] w-full" id="tts-btn-voice" title="Выбор голоса">
            <span class="material-symbols-outlined text-[14px] text-[#ccc3d8]/60" style="font-variation-settings:'FILL' 1;">record_voice_over</span>
            <span id="tts-selected-voice-label" class="flex-1 text-left truncate">Загрузка...</span>
            <span class="material-symbols-outlined text-[14px] text-[#4a4455]">expand_more</span>
          </button>
          <div class="absolute top-[calc(100%+8px)] left-0 bg-[#1b1b22]/95 border border-[#8e52ff]/35 rounded-[12px] p-1.5 hidden flex-col gap-[2px] shadow-[0_12px_32px_rgba(0,0,0,0.7)] backdrop-blur-md max-h-[320px] overflow-y-auto z-50 w-[205px]" id="tts-voice-menu">
            <div class="text-[9px] uppercase tracking-widest text-[#8e52ff] px-2 mb-1 opacity-70">Голоса</div>
            <!-- Заполняется динамически -->
          </div>
        </div>

        <div class="w-px h-5 bg-[#4a4455]/30 mx-0.5 flex-shrink-0" data-sinc-drag-region></div>

        <!-- ⚡ Скорость -->
        <div class="relative w-[62px] flex-shrink-0" id="tts-speed-wrapper">
          <button class="bg-transparent text-[#e4e1e9] border-none flex items-center justify-center gap-1 w-full px-1 py-1 rounded-full text-[11px] cursor-pointer transition-all hover:bg-[#3a3545]" id="tts-btn-speed" title="Скорость воспроизведения (можно крутить колесиком мыши)">
            <span class="material-symbols-outlined text-[14px] text-[#45a29e]">bolt</span>
            <span id="tts-selected-speed-label">1.0x</span>
          </button>
          <!-- Выпадающее меню скорости -->
          <div class="absolute top-[calc(100%+8px)] left-1/2 -translate-x-1/2 bg-[#1b1b22]/95 border border-[#8e52ff]/35 rounded-[12px] p-2 w-[84px] hidden flex-col shadow-[0_12px_32px_rgba(0,0,0,0.7)] backdrop-blur-md z-50" id="tts-speed-menu">
            <div class="text-[9px] uppercase tracking-widest text-[#8e52ff] px-2 mb-2 opacity-70">Скорость</div>
            <div class="flex flex-row relative">
              <div class="flex flex-col flex-1 gap-1" id="tts-speed-list">
                <!-- Заполняется динамически -->
              </div>
              <div class="relative w-6 ml-1 flex flex-col items-center justify-center">
                <input type="range" id="tts-speed-slider" min="0.5" max="3.0" step="0.05" value="1.0" title="Тонкая настройка скорости"
                       style="position: absolute; transform: rotate(90deg); width: 240px; height: 4px;">
              </div>
            </div>
          </div>
        </div>

        <div class="w-px h-5 bg-[#4a4455]/30 mx-0.5 flex-shrink-0" data-sinc-drag-region></div>

        <!-- 🔊 Громкость озвучки -->
        <div class="relative w-[64px] flex-shrink-0" id="tts-volume-wrapper">
          <button class="bg-transparent text-[#e4e1e9] border-none flex items-center justify-center gap-1 w-full px-1 py-1 rounded-full text-[11px] cursor-pointer transition-all hover:bg-[#3a3545]" id="tts-btn-volume" title="Громкость озвучки (можно крутить колесиком мыши)">
            <span class="material-symbols-outlined text-[14px] text-[#d2bbff]" id="tts-volume-icon" style="font-variation-settings:'FILL' 1;">volume_up</span>
            <span id="tts-selected-volume-label">100%</span>
          </button>
          <!-- Выпадающее меню громкости -->
          <div class="absolute top-[calc(100%+8px)] left-1/2 -translate-x-1/2 bg-[#1b1b22]/95 border border-[#8e52ff]/35 rounded-[12px] p-2 w-[88px] hidden flex-col shadow-[0_12px_32px_rgba(0,0,0,0.7)] backdrop-blur-md z-50" id="tts-volume-menu">
            <div class="text-[9px] uppercase tracking-widest text-[#8e52ff] px-1.5 mb-2 opacity-70">Громкость</div>
            <div class="flex flex-row relative">
              <div class="flex flex-col flex-1 gap-1" id="tts-volume-list">
                <!-- Заполняется динамически -->
              </div>
              <div class="relative w-6 ml-1 flex flex-col items-center justify-center">
                <input type="range" id="tts-volume-slider" min="0" max="2.0" step="0.05" value="1.0" title="Плавная регулировка громкости (до 200% с усилением)"
                       style="position: absolute; transform: rotate(-90deg); width: 175px; height: 4px;">
              </div>
            </div>
          </div>
        </div>

        <!-- Divider перед Translate -->
        <div class="w-px h-5 bg-[#4a4455]/30 mx-1 flex-shrink-0" data-sinc-drag-region></div>

        <!-- 文A Перевод -->
        <button class="bg-transparent text-[#ccc3d8] border-none flex items-center justify-center w-7 h-7 rounded-md cursor-pointer transition-all hover:bg-[#3a3545] hover:text-[#7bd6d1] outline-none ${isMain ? 'mx-2' : 'mx-0.5'}" id="tts-btn-translate" title="Переводить перед чтением">
          <span class="material-symbols-outlined text-[18px]">translate</span>
        </button>

        ${isMain ? '' : `
        <div class="w-px h-5 bg-[#4a4455]/30 mx-0.5 flex-shrink-0" data-sinc-drag-region></div>
        <button class="bg-transparent text-[#ccc3d8] border-none flex items-center justify-center w-7 h-7 rounded-md cursor-pointer transition-all hover:bg-[#3a3545] hover:text-white outline-none" id="tts-btn-expand" title="Дополнительно">
          <span class="material-symbols-outlined text-[18px]" id="tts-expand-icon">open_in_full</span>
        </button>
        `}
      </div>
    </div>
  `;

  // Инициализация логики компонента
  initTtsWidgetLogic(container, isMain);
};

function initTtsWidgetLogic(container, isMain) {
  const PREFERRED_VOICES = [
    { label: 'Светлана (RU, Online)', lang: 'ru', edgeId: 'ru-RU-SvetlanaNeural' },
    { label: 'Дмитрий (RU, Online)',  lang: 'ru', edgeId: 'ru-RU-DmitryNeural'   },
    { label: 'Guy (EN, Online)',       lang: 'en', edgeId: 'en-US-GuyNeural'       },
    { label: 'Aria (EN, Online)',      lang: 'en', edgeId: 'en-US-AriaNeural'      },
    { label: 'Jenny (EN, Online)',     lang: 'en', edgeId: 'en-US-JennyNeural'     },
    { label: 'Katja (DE, Online)',     lang: 'de', edgeId: 'de-DE-KatjaNeural'     },
    { label: 'Denise (FR, Online)',    lang: 'fr', edgeId: 'fr-FR-DeniseNeural'    },
    { label: 'Alvaro (ES, Online)',    lang: 'es', edgeId: 'es-ES-AlvaroNeural'    },
    { label: 'Xiaoxiao (CN, Online)', lang: 'zh', edgeId: 'zh-CN-XiaoxiaoNeural'  },
  ];

  const GEMINI_LIVE_VOICES = [
    { label: '✨ Aoede (Gemini Ж, мягкий)',    id: 'gemini:Aoede'  },
    { label: '✨ Charon (Gemini М, глубокий)', id: 'gemini:Charon' },
    { label: '✨ Kore (Gemini Ж, чёткий)',     id: 'gemini:Kore'   },
    { label: '✨ Fenrir (Gemini М, мощный)',   id: 'gemini:Fenrir' },
    { label: '✨ Leda (Gemini Ж, тёплый)',     id: 'gemini:Leda'   },
    { label: '✨ Puck (Gemini М, бодрый)',     id: 'gemini:Puck'   },
    { label: '✨ Zephyr (Gemini Ж, живой)',    id: 'gemini:Zephyr' },
    { label: '✨ Orus (Gemini М, спокойный)',  id: 'gemini:Orus'   },
  ];

  // 0.5 на самом верху, 3.0 в самом низу
  const SPEEDS = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 2.75, 3.0];
  // 200% (Турбо-буст) сверху, 0% снизу
  const VOLUMES = [2.0, 1.5, 1.25, 1.0, 0.75, 0.5, 0.25, 0.0];

  // DOM Elements
  const btnVoice = container.querySelector('#tts-btn-voice');
  const voiceMenu = container.querySelector('#tts-voice-menu');
  const voiceLabel = container.querySelector('#tts-selected-voice-label');
  
  const btnSpeed = container.querySelector('#tts-btn-speed');
  const speedMenu = container.querySelector('#tts-speed-menu');
  const speedList = container.querySelector('#tts-speed-list');
  const speedLabel = container.querySelector('#tts-selected-speed-label');
  const speedSlider = container.querySelector('#tts-speed-slider');

  const btnVolume = container.querySelector('#tts-btn-volume');
  const volumeMenu = container.querySelector('#tts-volume-menu');
  const volumeList = container.querySelector('#tts-volume-list');
  const volumeLabel = container.querySelector('#tts-selected-volume-label');
  const volumeIcon = container.querySelector('#tts-volume-icon');
  const volumeSlider = container.querySelector('#tts-volume-slider');

  const btnPlay = container.querySelector('#tts-widget-play');
  const playIcon = container.querySelector('#tts-widget-play-icon');
  const btnStop = container.querySelector('#tts-widget-stop');
  const btnTranslate = container.querySelector('#tts-btn-translate');
  
  let currentVoice = PREFERRED_VOICES[0].edgeId;
  let currentSpeed = 1.0;
  let currentVolume = 1.0;
  let isPlaying = false;
  let isPaused = false;
  let isPrebuffering = false;
  let bufferedChars = 0;
  let targetBufferChars = 0;
  let currentTranslate = false;

  let currentInstalledVoices = [];

  function rebuildVoicesMenu(installedVoices) {
    if (installedVoices !== undefined) {
      currentInstalledVoices = installedVoices;
    }
    const ruVoices = PREFERRED_VOICES.slice(0, 2);
    const otherEdgeVoices = PREFERRED_VOICES.slice(2);

    let html = `<div class="text-[9px] uppercase tracking-widest text-[#8e52ff] px-2 py-0.5 opacity-80">Русские (Edge Online)</div>`;
    html += ruVoices.map(v => 
      `<div class="px-2 py-1.5 text-[11px] cursor-pointer hover:bg-[#8e52ff]/20 rounded-md transition-colors voice-item" data-id="${v.edgeId}" data-label="${v.label}">${v.label}</div>`
    ).join('');

    html += `<div class="h-px bg-[#4a4455]/40 my-1"></div>`;
    html += `<div class="text-[9px] uppercase tracking-widest text-[#7bd6d1] font-semibold px-2 py-0.5">Gemini Live API (RU/EN)</div>`;
    html += GEMINI_LIVE_VOICES.map(v =>
      `<div class="px-2 py-1.5 text-[11px] cursor-pointer hover:bg-[#8e52ff]/20 rounded-md transition-colors voice-item" data-id="${v.id}" data-label="${v.label}">${v.label}</div>`
    ).join('');

    html += `<div class="h-px bg-[#4a4455]/40 my-1"></div>`;
    html += `<div class="text-[9px] uppercase tracking-widest text-[#8e52ff] px-2 py-0.5 opacity-70">Иностранные (Edge Online)</div>`;
    html += otherEdgeVoices.map(v => 
      `<div class="px-2 py-1.5 text-[11px] cursor-pointer hover:bg-[#8e52ff]/20 rounded-md transition-colors voice-item" data-id="${v.edgeId}" data-label="${v.label}">${v.label}</div>`
    ).join('');

    if (currentInstalledVoices.length > 0) {
      html += `<div class="h-px bg-[#4a4455]/40 my-1"></div>`;
      html += `<div class="text-[9px] uppercase tracking-widest text-[#d2bbff] px-2 py-0.5 opacity-75">Локальные (Offline)</div>`;
    }
    currentInstalledVoices.forEach(voiceFile => {
      let label = voiceFile;
      if (voiceFile === 'ru_RU-dmitri-medium.onnx') {
        label = 'Дмитрий (RU, Local)';
      } else if (voiceFile === 'ru_RU-irina-medium.onnx') {
        label = 'Ирина (RU, Local)';
      } else {
        label = `${voiceFile.replace('.onnx', '')} (Local)`;
      }
      html += `<div class="px-2 py-1.5 text-[11px] cursor-pointer hover:bg-[#8e52ff]/20 rounded-md transition-colors voice-item" data-id="${voiceFile}" data-label="${label}">${label}</div>`;
    });

    voiceMenu.innerHTML = html;

    voiceMenu.querySelectorAll('.voice-item').forEach(item => {
      item.addEventListener('click', () => {
        voiceMenu.querySelectorAll('.voice-item').forEach(i => {
          i.classList.remove('bg-[#8e52ff]/20', 'text-[#8e52ff]');
        });
        item.classList.add('bg-[#8e52ff]/20', 'text-[#8e52ff]');
        currentVoice = item.dataset.id;
        voiceLabel.textContent = item.dataset.label;
        closeAllMenus();

        const isLocal = currentVoice.endsWith('.onnx');
        const isGemini = currentVoice.startsWith('gemini:');
        notifyChange('setting', {
          voice: currentVoice,
          tts_engine: isLocal ? 'local' : (isGemini ? 'gemini' : 'edge'),
          tts_local_voice: isLocal ? currentVoice : undefined
        });
      });
    });

    // Подсвечиваем активный голос
    let found = false;
    voiceMenu.querySelectorAll('.voice-item').forEach(i => {
      if (i.dataset.id === currentVoice) {
        i.classList.add('bg-[#8e52ff]/20', 'text-[#8e52ff]');
        voiceLabel.textContent = i.dataset.label;
        found = true;
      }
    });
    if (!found && PREFERRED_VOICES.length > 0) {
      voiceLabel.textContent = PREFERRED_VOICES[0].label;
    }
  }

  rebuildVoicesMenu([]);

  // Render Speeds
  speedList.innerHTML += SPEEDS.map(s => 
    `<div class="px-2 py-0 text-[11px] flex items-center h-[20px] cursor-pointer hover:bg-[#8e52ff]/20 rounded-md transition-colors speed-item" data-speed="${s}">${s}x</div>`
  ).join('');

  // Render Volumes
  if (volumeList) {
    volumeList.innerHTML = VOLUMES.map(v =>
      `<div class="px-1.5 py-0 text-[11px] flex items-center h-[22px] cursor-pointer hover:bg-[#8e52ff]/20 rounded-md transition-colors volume-item" data-volume="${v}">${Math.round(v * 100)}%</div>`
    ).join('');
  }

  // Helper function to update window size for Tauri (only for floating widget)
  function setWindowExpanded(expanded) {
    if (!isMain && window.__TAURI__) {
      container.dispatchEvent(new CustomEvent('tts-menu-toggled', {
        detail: { expanded },
        bubbles: true
      }));
    }
  }

  // Menus toggling
  function closeAllMenus() {
    const wasOpen = !voiceMenu.classList.contains('hidden') || !speedMenu.classList.contains('hidden') || (volumeMenu && !volumeMenu.classList.contains('hidden'));
    voiceMenu.classList.add('hidden');
    voiceMenu.classList.remove('flex');
    speedMenu.classList.add('hidden');
    speedMenu.classList.remove('flex');
    if (volumeMenu) {
      volumeMenu.classList.add('hidden');
      volumeMenu.classList.remove('flex');
    }
    btnVoice.classList.remove('bg-[#3a3545]');
    btnSpeed.classList.remove('bg-[#3a3545]');
    if (btnVolume) btnVolume.classList.remove('bg-[#3a3545]');
    if (wasOpen) setWindowExpanded(false);
  }

  container.closeMenus = closeAllMenus;

  document.addEventListener('click', closeAllMenus);

  btnVoice.addEventListener('click', (e) => {
    e.stopPropagation();
    const isHidden = voiceMenu.classList.contains('hidden');
    closeAllMenus();
    if (isHidden) {
      voiceMenu.classList.remove('hidden');
      voiceMenu.classList.add('flex');
      setWindowExpanded(true);
    }
  });

  btnSpeed.addEventListener('click', (e) => {
    e.stopPropagation();
    const isHidden = speedMenu.classList.contains('hidden');
    closeAllMenus();
    if (isHidden) {
      speedMenu.classList.remove('hidden');
      speedMenu.classList.add('flex');
      setWindowExpanded(true);
    }
  });

  if (btnVolume && volumeMenu) {
    btnVolume.addEventListener('click', (e) => {
      e.stopPropagation();
      const isHidden = volumeMenu.classList.contains('hidden');
      closeAllMenus();
      if (isHidden) {
        volumeMenu.classList.remove('hidden');
        volumeMenu.classList.add('flex');
        setWindowExpanded(true);
      }
    });
    volumeMenu.addEventListener('click', (e) => e.stopPropagation());
  }

  voiceMenu.addEventListener('click', (e) => e.stopPropagation());
  speedMenu.addEventListener('click', (e) => e.stopPropagation());

  // Dispatch global custom event
  function notifyChange(action, payload) {
    container.dispatchEvent(new CustomEvent('tts-widget-event', {
      detail: { action, ...payload },
      bubbles: true
    }));
  }

  // Speed Select
  function updateSpeedUI(val) {
    currentSpeed = val;
    speedLabel.textContent = val.toFixed(2).replace(/\.00$/, '.0') + 'x';
    speedSlider.value = val;
    speedList.querySelectorAll('.speed-item').forEach(i => {
      i.classList.remove('bg-[#8e52ff]/20', 'text-[#8e52ff]', 'font-bold');
      if (parseFloat(i.dataset.speed) === val) {
        i.classList.add('bg-[#8e52ff]/20', 'text-[#8e52ff]', 'font-bold');
      }
    });
  }

  // Volume Select
  function updateVolumeUI(val) {
    const clamped = Math.max(0, Math.min(2.0, parseFloat(val) !== undefined && !isNaN(parseFloat(val)) ? parseFloat(val) : 1.0));
    currentVolume = clamped;
    const pct = Math.round(clamped * 100);
    if (volumeLabel) volumeLabel.textContent = `${pct}%`;
    if (volumeSlider) volumeSlider.value = String(clamped);
    if (volumeIcon) {
      if (pct === 0) {
        volumeIcon.textContent = 'volume_off';
        volumeIcon.style.color = '#ff5c5c';
      } else if (pct < 50) {
        volumeIcon.textContent = 'volume_down';
        volumeIcon.style.color = '#d2bbff';
      } else if (pct > 100) {
        volumeIcon.textContent = 'volume_up';
        volumeIcon.style.color = '#7bd6d1';
      } else {
        volumeIcon.textContent = 'volume_up';
        volumeIcon.style.color = '#d2bbff';
      }
    }
    if (volumeList) {
      volumeList.querySelectorAll('.volume-item').forEach(i => {
        i.classList.remove('bg-[#8e52ff]/20', 'text-[#8e52ff]', 'font-bold');
        if (Math.abs(parseFloat(i.dataset.volume) - clamped) < 0.02) {
          i.classList.add('bg-[#8e52ff]/20', 'text-[#8e52ff]', 'font-bold');
        }
      });
    }
  }

  // Синхронизируем UI с сохраненным значением скорости и громкости при старте
  updateSpeedUI(currentSpeed);
  updateVolumeUI(currentVolume);

  speedList.querySelectorAll('.speed-item').forEach(item => {
    item.addEventListener('click', () => {
      const val = parseFloat(item.dataset.speed);
      updateSpeedUI(val);
      closeAllMenus();
      notifyChange('setting', { speed: val });
    });
  });

  speedSlider.addEventListener('input', (e) => {
    const val = parseFloat(e.target.value);
    updateSpeedUI(val);
    notifyChange('setting', { speed: val });
  });

  // Колесо мыши на кнопке скорости (шаг 0.05x)
  btnSpeed.addEventListener('wheel', (e) => {
    e.preventDefault();
    const delta = e.deltaY < 0 ? 0.05 : -0.05;
    const nextSpeed = Math.round(Math.max(0.5, Math.min(3.0, currentSpeed + delta)) * 20) / 20;
    updateSpeedUI(nextSpeed);
    notifyChange('setting', { speed: nextSpeed });
  }, { passive: false });

  if (volumeList) {
    volumeList.querySelectorAll('.volume-item').forEach(item => {
      item.addEventListener('click', () => {
        const val = parseFloat(item.dataset.volume);
        updateVolumeUI(val);
        closeAllMenus();
        notifyChange('setting', { volume: val });
      });
    });
  }

  if (volumeSlider) {
    volumeSlider.addEventListener('input', (e) => {
      const val = parseFloat(e.target.value);
      updateVolumeUI(val);
      notifyChange('setting', { volume: val });
    });
  }

  if (btnVolume) {
    // Колесо мыши прямо на кнопке громкости (шаг 5%, до 200%)
    btnVolume.addEventListener('wheel', (e) => {
      e.preventDefault();
      const delta = e.deltaY < 0 ? 0.05 : -0.05;
      const nextVol = Math.round(Math.max(0, Math.min(2.0, currentVolume + delta)) * 20) / 20;
      updateVolumeUI(nextVol);
      notifyChange('setting', { volume: nextVol });
    }, { passive: false });
  }

  // Buttons
  btnPlay.addEventListener('click', (e) => {
    e.stopPropagation();
    if (isPlaying && isPrebuffering) {
      // Принудительный запуск озвучки при клике по мигающей кнопке Play во время накопления стартового буфера
      notifyChange('force_play', {});
    } else {
      notifyChange(isPlaying ? 'pause' : 'play', {});
    }
  });

  btnStop.addEventListener('click', (e) => {
    e.stopPropagation();
    notifyChange('stop', {});
  });

  btnTranslate.addEventListener('click', (e) => {
    e.stopPropagation();
    currentTranslate = !currentTranslate;
    notifyChange('setting', { translate: currentTranslate });
  });

  // Export API to update state from outside
  container.updateState = function(state) {
    if (state.installedVoices !== undefined) {
      rebuildVoicesMenu(state.installedVoices);
    }
    if (state.isPrebuffering !== undefined) {
      isPrebuffering = !!state.isPrebuffering;
    }
    if (state.bufferedChars !== undefined) {
      bufferedChars = state.bufferedChars;
    }
    if (state.targetBufferChars !== undefined) {
      targetBufferChars = state.targetBufferChars;
    }
    if (state.isPlaying !== undefined) {
      isPlaying = state.isPlaying;
      if (isPlaying) isPaused = false;
      if (!isPlaying) isPrebuffering = false;
    }
    if (state.isPaused !== undefined) {
      isPaused = state.isPaused;
      if (isPaused) isPrebuffering = false;
    }
    // Пока идёт накопление стартового буфера (isPrebuffering), показываем иконку play_arrow (ожидание старта / клик для принудительного старта)
    playIcon.textContent = (isPlaying && !isPrebuffering) ? 'pause' : 'play_arrow';

    // Управление двойным кольцевым прогресс-баром
    const progressBufferedCircle = container.querySelector('#tts-widget-progress-buffered');
    const progressBufferedInnerCircle = container.querySelector('#tts-widget-progress-buffered-inner');
    const progressPlayedCircle = container.querySelector('#tts-widget-progress-played');
    const OUTER_CIRC = 122.52;
    const INNER_CIRC = 105.56;

    if (isPlaying === false && isPaused === false) {
      if (progressBufferedCircle) progressBufferedCircle.style.strokeDashoffset = OUTER_CIRC;
      if (progressBufferedInnerCircle) progressBufferedInnerCircle.style.strokeDashoffset = INNER_CIRC;
      if (progressPlayedCircle) progressPlayedCircle.style.strokeDashoffset = INNER_CIRC;
    }

    if (state.percentBuffered !== undefined) {
      const clampedBuf = Math.min(100, Math.max(0, state.percentBuffered || 0));
      if (progressBufferedCircle) {
        progressBufferedCircle.style.strokeDashoffset = OUTER_CIRC - (clampedBuf / 100) * OUTER_CIRC;
      }
      if (progressBufferedInnerCircle) {
        progressBufferedInnerCircle.style.strokeDashoffset = INNER_CIRC - (clampedBuf / 100) * INNER_CIRC;
      }
    }
    if (state.percentPlayed !== undefined && progressPlayedCircle) {
      const clampedPlay = Math.min(100, Math.max(0, state.percentPlayed || 0));
      progressPlayedCircle.style.strokeDashoffset = INNER_CIRC - (clampedPlay / 100) * INNER_CIRC;
    }

    // Управляем пульсацией/миганием кнопки Play
    btnPlay.classList.remove('play-pulse', 'pause-pulse', 'prebuffer-pulse');
    if (isPlaying && isPrebuffering) {
      btnPlay.classList.add('prebuffer-pulse');
      const progressHint = targetBufferChars > 0 ? ` (${bufferedChars}/${targetBufferChars} симв.)` : '';
      btnPlay.title = `Накопление буфера${progressHint} — нажмите Play для немедленного старта`;
    } else if (isPlaying) {
      btnPlay.classList.add('play-pulse');
      btnPlay.title = 'Пауза';
    } else if (isPaused) {
      btnPlay.classList.add('pause-pulse');
      btnPlay.title = 'Продолжить';
    } else {
      btnPlay.title = 'Озвучить';
    }

    const wrapper = container.querySelector('#tts-play-stop-wrapper');
    const stopContainer = container.querySelector('.stop-btn-container');
    if (wrapper) {
      if (isPlaying || isPaused) {
        wrapper.classList.add('can-stop');
        if (stopContainer && wrapper.matches(':hover')) {
          stopContainer.style.opacity = '1';
          stopContainer.style.transform = 'translateY(-50%) translateX(0)';
          stopContainer.style.pointerEvents = 'auto';
        }
      } else {
        wrapper.classList.remove('can-stop');
        if (stopContainer) {
          stopContainer.style.opacity = '0';
          stopContainer.style.transform = 'translateY(-50%) translateX(-10px)';
          stopContainer.style.pointerEvents = 'none';
        }
      }
    }

    const badge = container.querySelector('#tts-widget-pause-badge');
    if (badge) {
      if (isPaused) {
        badge.classList.remove('hidden');
        badge.classList.add('badge-pulse');
      } else {
        badge.classList.add('hidden');
        badge.classList.remove('badge-pulse');
      }
    }
    if (state.speed !== undefined) {
      updateSpeedUI(state.speed);
    }
    if (state.volume !== undefined) {
      updateVolumeUI(state.volume);
    }
    if (state.voice !== undefined) {
      currentVoice = state.voice;
      voiceMenu.querySelectorAll('.voice-item').forEach(i => {
        i.classList.remove('bg-[#8e52ff]/20', 'text-[#8e52ff]');
        if (i.dataset.id === currentVoice) {
          i.classList.add('bg-[#8e52ff]/20', 'text-[#8e52ff]');
          voiceLabel.textContent = i.dataset.label;
        }
      });
    }
    if (state.translate !== undefined) {
      currentTranslate = state.translate;
      btnTranslate.style.color = currentTranslate ? '#7bd6d1' : '';
    }
  };

  // JS обработка плавного появления кнопки Стоп при наведении (защита от сбоев CSS/CSP)
  const playStopWrapper = container.querySelector('#tts-play-stop-wrapper');
  const stopBtnContainer = container.querySelector('.stop-btn-container');
  if (playStopWrapper && stopBtnContainer) {
    playStopWrapper.addEventListener('mouseenter', () => {
      if (playStopWrapper.classList.contains('can-stop')) {
        stopBtnContainer.style.opacity = '1';
        stopBtnContainer.style.transform = 'translateY(-50%) translateX(0)';
        stopBtnContainer.style.pointerEvents = 'auto';
      }
    });
    playStopWrapper.addEventListener('mouseleave', () => {
      stopBtnContainer.style.opacity = '0';
      stopBtnContainer.style.transform = 'translateY(-50%) translateX(-10px)';
      stopBtnContainer.style.pointerEvents = 'none';
    });
  }

  // Асинхронная инициализация настроек из бэкенда
  function applyInitialConfig(config) {
    if (config.tts_voice) {
      currentVoice = config.tts_voice;
      voiceMenu.querySelectorAll('.voice-item').forEach(i => {
        i.classList.remove('bg-[#8e52ff]/20', 'text-[#8e52ff]');
        if (i.dataset.id === currentVoice) {
          i.classList.add('bg-[#8e52ff]/20', 'text-[#8e52ff]');
          voiceLabel.textContent = i.dataset.label;
        }
      });
    }
    if (config.tts_speed) {
      currentSpeed = config.tts_speed;
      updateSpeedUI(currentSpeed);
    }
    if (config.tts_volume !== undefined) {
      currentVolume = config.tts_volume;
      updateVolumeUI(currentVolume);
    }
    if (config.tts_translate !== undefined) {
      currentTranslate = config.tts_translate;
      if (btnTranslate) {
        btnTranslate.style.color = currentTranslate ? '#7bd6d1' : '';
      }
    }
  }

  if (window.__TAURI__) {
    window.__TAURI__.core.invoke('load_config').then((config) => {
      applyInitialConfig(config);
    }).catch(err => {
      console.error("[TtsWidget] Failed to load config from backend:", err);
      const savedSettings = JSON.parse(localStorage.getItem('tts-settings') || '{}');
      applyInitialConfig({
        tts_voice: savedSettings.voice,
        tts_speed: savedSettings.speed,
        tts_volume: savedSettings.volume,
        tts_translate: savedSettings.translate
      });
    });
  } else {
    const savedSettings = JSON.parse(localStorage.getItem('tts-settings') || '{}');
    applyInitialConfig({
      tts_voice: savedSettings.voice,
      tts_speed: savedSettings.speed,
      tts_volume: savedSettings.volume,
      tts_translate: savedSettings.translate
    });
  }
}

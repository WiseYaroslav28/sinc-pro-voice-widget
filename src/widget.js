// widget.js
// Логика плавающего виджета

document.addEventListener('DOMContentLoaded', () => {
  // Кросс-версионное получение текущего окна Tauri
  let appWindow = null;
  if (window.__TAURI__) {
    if (window.__TAURI__.webviewWindow) {
      appWindow = window.__TAURI__.webviewWindow.getCurrentWebviewWindow();
    } else if (window.__TAURI__.window) {
      appWindow = window.__TAURI__.window.getCurrentWindow();
    }
  }

  const PAD_LEFT = 44;
  const PAD_TOP = 22;
  let widgetScale = 1.0;
  let cachedWindowPos = { x: 0, y: 0 };
  let isPositionInitialized = false;
  let savedConfigPos = null;

  // Скрываем/показываем виджет при старте в зависимости от режима
  if (window.__TAURI__ && appWindow) {
    const { invoke } = window.__TAURI__.core;
    invoke('is_minimized_startup').then((isMinimized) => {
      invoke('load_config').then(async (config) => {
        if (config && typeof config.widget_x === 'number' && typeof config.widget_y === 'number') {
          savedConfigPos = { x: config.widget_x, y: config.widget_y };
          localStorage.setItem('widget_pos', JSON.stringify(savedConfigPos));
        }
        if (config && config.widget_scale !== undefined) {
          await applyWidgetScale(config.widget_scale);
        }
        const widgetMode = config.widget_mode !== undefined ? config.widget_mode : 2;
        await initPosition(config);
        if (isMinimized || widgetMode === 0 || widgetMode === 1) {
          document.body.classList.add('window-hidden');
          appWindow.hide().catch(console.error);
        } else {
          document.body.classList.remove('window-hidden');
          appWindow.show().catch(console.error);
        }
      }).catch(async (err) => {
        console.error('[Widget] Failed to load config:', err);
        const widgetMode = parseInt(localStorage.getItem('widgetMode') || '2', 10);
        await initPosition();
        if (isMinimized || widgetMode === 0 || widgetMode === 1) {
          document.body.classList.add('window-hidden');
          appWindow.hide().catch(console.error);
        } else {
          document.body.classList.remove('window-hidden');
          appWindow.show().catch(console.error);
        }
      });
    }).catch(async () => {
      const widgetMode = parseInt(localStorage.getItem('widgetMode') || '2', 10);
      await initPosition();
      if (widgetMode === 0 || widgetMode === 1) {
        document.body.classList.add('window-hidden');
        appWindow.hide().catch(console.error);
      } else {
        document.body.classList.remove('window-hidden');
        appWindow.show().catch(console.error);
      }
    });
  }

  const root = document.getElementById('tts-widget-root');
  const widgetContainer = document.getElementById('widget-container');
  const expandedRow = document.getElementById('expanded-row');
  let btnExpand = null;
  let expandIcon = null;

  let isRowExpanded = false;
  let isDropdownOpen = false;
  let currentRegionState = 'hover_collapsed';
  let hoveredPlayWhileCollapsed = false;
  let playHoverStartX = null;

  async function applyWidgetScale(scale) {
    const clamped = Math.max(0.7, Math.min(1.5, parseFloat(scale) || 1.0));
    widgetScale = clamped;
    if (widgetContainer) {
      widgetContainer.style.transform = clamped === 1 ? '' : `scale(${clamped})`;
    }
    if (window.__TAURI__) {
      const { invoke } = window.__TAURI__.core;
      const dpr = window.devicePixelRatio || 1;
      const winW = Math.round((520 * widgetScale + 88) * dpr);
      const winH = Math.round((440 * widgetScale + 60) * dpr);
      try {
        await invoke('resize_window', { width: winW, height: winH });
      } catch (_) {}
      setTimeout(() => updateClickRegion(), 40);
    }
  }

  function persistWidgetPos(x, y) {
    const rx = Math.round(x);
    const ry = Math.round(y);
    cachedWindowPos = { x: rx, y: ry };
    savedConfigPos = { x: rx, y: ry };
    localStorage.setItem('widget_pos', JSON.stringify({ x: rx, y: ry }));
    if (window.__TAURI__) {
      window.__TAURI__.core.invoke('update_config_fields', {
        fields: { widget_x: rx, widget_y: ry }
      }).catch(() => {});
    }
  }

  // Принудительная инициализация WinAPI SetWindowPos для обхода бага с системной рамкой DWM
  async function initPosition(cfg) {
    if (!window.__TAURI__ || !appWindow) return;
    const { invoke } = window.__TAURI__.core;
    try {
      await new Promise(r => setTimeout(r, 40));
      const dpr = window.devicePixelRatio || 1;
      const winW = Math.round((520 * widgetScale + 88) * dpr);
      const winH = Math.round((440 * widgetScale + 60) * dpr);
      let pos = await appWindow.outerPosition();

      // Пробуем восстановить сохраненные координаты из config.json или localStorage
      let candidate = null;
      if (cfg && typeof cfg.widget_x === 'number' && typeof cfg.widget_y === 'number') {
        candidate = { x: cfg.widget_x, y: cfg.widget_y };
      } else if (savedConfigPos && typeof savedConfigPos.x === 'number' && typeof savedConfigPos.y === 'number') {
        candidate = savedConfigPos;
      } else {
        const savedPos = localStorage.getItem('widget_pos');
        if (savedPos) {
          try {
            const parsed = JSON.parse(savedPos);
            if (parsed && typeof parsed.x === 'number' && typeof parsed.y === 'number') {
              candidate = parsed;
            }
          } catch (_) {}
        }
      }

      if (candidate) {
        let isInsideAnyMonitor = true;
        try {
          const monitors = typeof appWindow.availableMonitors === 'function'
            ? await appWindow.availableMonitors()
            : (window.__TAURI__.window?.availableMonitors ? await window.__TAURI__.window.availableMonitors() : []);
          if (Array.isArray(monitors) && monitors.length > 0) {
            isInsideAnyMonitor = false;
            for (const mon of monitors) {
              const mx = mon.position.x;
              const my = mon.position.y;
              const mw = mon.size.width;
              const mh = mon.size.height;
              if (candidate.x >= mx - 350 && candidate.x < mx + mw && candidate.y >= my - 350 && candidate.y < my + mh) {
                isInsideAnyMonitor = true;
                break;
              }
            }
          }
        } catch (_) {
          isInsideAnyMonitor = candidate.x > -10000 && candidate.x < 20000 && candidate.y > -10000 && candidate.y < 20000;
        }
        if (isInsideAnyMonitor) {
          pos = { x: Math.round(candidate.x), y: Math.round(candidate.y) };
        }
      }

      await invoke('resize_bottom_up_phys', {
        width: winW,
        height: winH,
        x: pos.x,
        y: pos.y
      });
      cachedWindowPos = { x: pos.x, y: pos.y };
      isPositionInitialized = true;
      updateClickRegion();
    } catch (e) {
      isPositionInitialized = true;
      console.error('[Widget] initPosition WinAPI failed:', e);
    }
  }

  function startWidgetDrag() {
    if (!window.__TAURI__) return;
    const { invoke } = window.__TAURI__.core;
    const dpr = window.devicePixelRatio || 1;
    // Вычисляем точный физический отступ от верха HWND до верхней границы видимой капсулы (#widget-container),
    // чтобы капсулу можно было прижать к самому верху экрана вплотную (0px без зазора)
    const domRect = widgetContainer ? widgetContainer.getBoundingClientRect() : null;
    const topCss = (domRect && domRect.top > 0) ? domRect.top : PAD_TOP;
    const topGlowOffsetPhys = Math.ceil(topCss * dpr);
    invoke('start_custom_drag', { topGlowOffsetPhys }).catch(console.error);
  }

  // Следим за перемещением виджета и сохраняем его позицию с дебаунсом
  if (window.__TAURI__ && appWindow) {
    let widgetTimeout = null;
    appWindow.onMoved(() => {
      if (!isPositionInitialized) return;
      clearTimeout(widgetTimeout);
      widgetTimeout = setTimeout(async () => {
        try {
          const pos = await appWindow.outerPosition();
          persistWidgetPos(pos.x, pos.y);
        } catch (_) {}
      }, 250);
    });
  }

  // Рендерим общий UI
  if (window.renderTtsWidget) {
    window.renderTtsWidget(root, false);
    btnExpand = document.getElementById('tts-btn-expand');
    expandIcon = document.getElementById('tts-expand-icon');
    
    // Навешиваем обработчик перетаскивания на drag handle
    const dragHandle = root.querySelector('#tts-widget-drag');
    if (dragHandle && window.__TAURI__ && appWindow) {
      dragHandle.addEventListener('mousedown', (e) => {
        if (e.buttons === 1) {
          e.preventDefault();
          e.stopPropagation();
          startWidgetDrag();
        }
      });
    }
  }

  // Централизованное перетаскивание виджета за фон и элементы с data-sinc-drag-region
  if (widgetContainer && window.__TAURI__ && appWindow) {
    widgetContainer.addEventListener('mousedown', (e) => {
      const isDragTarget = e.target.hasAttribute('data-sinc-drag-region') || 
                           e.target.hasAttribute('data-tauri-drag-region') || 
                           e.target === widgetContainer || 
                           e.target.closest('[data-sinc-drag-region]') ||
                           e.target.closest('[data-tauri-drag-region]');
      if (isDragTarget) {
        if (!e.target.closest('button, select, input, a, .voice-item, .speed-item, .volume-item')) {
          if (e.buttons === 1) {
            e.preventDefault();
            startWidgetDrag();
          }
        }
      }
    });
  }

  async function updateWindowHeight() {
    // Физический размер окна управляется через applyWidgetScale
  }

  // ======================================================================
  // ТОЧНЫЙ РАСЧЕТ ИНТЕРАКТИВНОЙ ОБЛАСТИ (БЕЗ ТЕНЕЙ И СИЯНИЯ) ДЛЯ NATIVE HIT-TEST
  // ======================================================================

  async function updateClickRegion(state) {
    if (!window.__TAURI__) return;
    const { invoke } = window.__TAURI__.core;
    if (state) currentRegionState = state;

    try {
      const scaleFactor = window.devicePixelRatio || 1;
      const rects = [];

      // Передаем ТОЛЬКО саму капсулу виджета (со скруглением 24px), без области тени вокруг неё!
      // Вся область тени (слева, справа, сверху, снизу) остается на 100% прозрачной для кликов мыши.
      const domRect = widgetContainer ? widgetContainer.getBoundingClientRect() : null;
      const pillX = domRect && domRect.left > 0 ? Math.round(domRect.left) : PAD_LEFT;
      const pillY = domRect && domRect.top > 0 ? Math.round(domRect.top) : PAD_TOP;

      const isHoverCollapsed = currentRegionState === 'hover_collapsed';
      const isStopPeek = isHoverCollapsed && widgetContainer && widgetContainer.classList.contains('stop-peek');
      const baseW = isHoverCollapsed ? (isStopPeek ? 148 : 114) : 500;
      const pillW = Math.round(baseW * widgetScale);
      const basePillH = (currentRegionState === 'expanded' || isRowExpanded) ? 100 : 54;
      const pillH = Math.round(Math.max(basePillH * widgetScale, domRect ? domRect.height : 0));

      const pad = isHoverCollapsed ? 0 : 4;
      rects.push({
        x: Math.max(0, pillX - pad),
        y: Math.max(0, pillY - pad),
        width: pillW + pad * 2,
        height: pillH + pad * 2,
        radius: Math.round(24 * widgetScale)
      });

      // Если открыто выпадающее меню голоса, скорости или громкости — добавляем его точный прямоугольник
      // и соединяем зазор между капсулой и меню, чтобы курсор не терял фокус при переходе в список
      if (currentRegionState === 'dropdown' || isDropdownOpen) {
        const voiceMenu = root ? root.querySelector('#tts-voice-menu') : null;
        const speedMenu = root ? root.querySelector('#tts-speed-menu') : null;
        const volumeMenu = root ? root.querySelector('#tts-volume-menu') : null;
        const openMenu = (voiceMenu && !voiceMenu.classList.contains('hidden')) ? voiceMenu
                       : ((speedMenu && !speedMenu.classList.contains('hidden')) ? speedMenu
                       : ((volumeMenu && !volumeMenu.classList.contains('hidden')) ? volumeMenu : null));
        if (openMenu) {
          const mr = openMenu.getBoundingClientRect();
          if (mr.width > 0 && mr.height > 0) {
            const topY = Math.min(Math.floor(mr.top), pillY + pillH - 2);
            rects.push({
              x: Math.floor(mr.left) - 4,
              y: topY,
              width: Math.ceil(mr.width) + 8,
              height: Math.ceil(mr.bottom - topY) + 4,
              radius: Math.round(14 * widgetScale)
            });
          }
        }
      }

      await invoke('set_click_region', {
        rects,
        scaleFactor
      });
    } catch (e) {
      console.error('[Widget] Region err:', e);
    }
  }

  let collapseDebounceTimer = null;

  const expandWidget = () => {
    if (collapseDebounceTimer) {
      clearTimeout(collapseDebounceTimer);
      collapseDebounceTimer = null;
    }
    if (widgetContainer && widgetContainer.classList.contains('hover-collapsed')) {
      widgetContainer.classList.remove('stop-peek');
      widgetContainer.classList.remove('hover-collapsed');
      updateClickRegion(isDropdownOpen ? 'dropdown' : (isRowExpanded ? 'expanded' : 'collapsed'));
    }
  };

  const collapseWidget = () => {
    if (collapseDebounceTimer) {
      clearTimeout(collapseDebounceTimer);
      collapseDebounceTimer = null;
    }
    hoveredPlayWhileCollapsed = false;
    playHoverStartX = null;

    if (widgetContainer) {
      const wasPeek = widgetContainer.classList.contains('stop-peek');
      widgetContainer.classList.remove('stop-peek');

      if (!widgetContainer.classList.contains('hover-collapsed')) {
        if (root && typeof root.closeMenus === 'function') {
          root.closeMenus();
        }
        isDropdownOpen = false;

        if (expandedRow) {
          expandedRow.classList.remove('flex');
          expandedRow.classList.add('hidden');
        }
        if (expandIcon) {
          expandIcon.textContent = 'open_in_full';
        }
        isRowExpanded = false;

        widgetContainer.classList.add('hover-collapsed');
        updateClickRegion('hover_collapsed');
      } else if (wasPeek) {
        updateClickRegion('hover_collapsed');
      }
    }
  };

  if (widgetContainer) {
    widgetContainer.classList.add('hover-collapsed');

    const playStopWrapper = root ? root.querySelector('#tts-play-stop-wrapper') : null;
    const playBtn = root ? root.querySelector('#tts-widget-play') : null;
    const stopBtnContainer = root ? root.querySelector('.stop-btn-container') : null;
    const extraContent = root ? root.querySelector('.tts-extra-content') : null;

    // Любое движение мыши внутри контейнера отменяет таймер сворачивания
    widgetContainer.addEventListener('mousemove', (e) => {
      if (collapseDebounceTimer) {
        clearTimeout(collapseDebounceTimer);
        collapseDebounceTimer = null;
      }
      if (!widgetContainer.classList.contains('hover-collapsed')) {
        return;
      }
      if (playBtn) {
        const pr = playBtn.getBoundingClientRect();
        // Наведение на саму кнопку Play НЕ раскрывает всю панель сразу,
        // а только показывает кнопку Стоп сбоку (если идет озвучка/пауза).
        if (e.clientX >= pr.left && e.clientX <= pr.right - 3) {
          hoveredPlayWhileCollapsed = true;
          if (playHoverStartX === null) {
            playHoverStartX = e.clientX;
          }
          if (playStopWrapper && playStopWrapper.classList.contains('can-stop') && !widgetContainer.classList.contains('stop-peek')) {
            widgetContainer.classList.add('stop-peek');
            updateClickRegion('hover_collapsed');
          }
        } else if (hoveredPlayWhileCollapsed && e.clientX > pr.right - 3 && (playHoverStartX === null || e.clientX >= playHoverStartX + 3)) {
          // Когда пользователь уводит мышку от кнопки Play вправо (в сторону кнопки Стоп) — панель разъезжается!
          expandWidget();
        }
      }
    });

    if (playBtn) {
      playBtn.addEventListener('mouseenter', (e) => {
        if (collapseDebounceTimer) {
          clearTimeout(collapseDebounceTimer);
          collapseDebounceTimer = null;
        }
        if (widgetContainer.classList.contains('hover-collapsed')) {
          hoveredPlayWhileCollapsed = true;
          playHoverStartX = e.clientX;
          if (playStopWrapper && playStopWrapper.classList.contains('can-stop') && !widgetContainer.classList.contains('stop-peek')) {
            widgetContainer.classList.add('stop-peek');
            updateClickRegion('hover_collapsed');
          }
        }
      });
    }

    if (stopBtnContainer) {
      stopBtnContainer.addEventListener('mouseenter', () => {
        if (hoveredPlayWhileCollapsed) {
          expandWidget();
        }
      });
    }

    if (extraContent) {
      extraContent.addEventListener('mouseenter', () => {
        if (hoveredPlayWhileCollapsed) {
          expandWidget();
        }
      });
    }
  }

  // При старте — свернутый режим
  updateWindowHeight();
  updateClickRegion('hover_collapsed');

  if (btnExpand && expandedRow) {
    btnExpand.addEventListener('click', (e) => {
      e.stopPropagation();
      const isHidden = expandedRow.classList.contains('hidden');
      if (isHidden) {
        expandedRow.classList.remove('hidden');
        expandedRow.classList.add('flex');
        expandIcon.textContent = 'close_fullscreen';
        isRowExpanded = true;
        updateWindowHeight();
        setTimeout(() => {
          updateClickRegion(isDropdownOpen ? 'dropdown' : 'expanded');
        }, 20);
      } else {
        expandedRow.classList.remove('flex');
        expandedRow.classList.add('hidden');
        expandIcon.textContent = 'open_in_full';
        isRowExpanded = false;
        updateWindowHeight();
        setTimeout(() => {
          updateClickRegion(isDropdownOpen ? 'dropdown' : 'collapsed');
        }, 20);
      }
    });
  }

  root.addEventListener('tts-menu-toggled', (e) => {
    isDropdownOpen = e.detail.expanded;
    updateWindowHeight();
    setTimeout(() => {
      updateClickRegion(isDropdownOpen ? 'dropdown' : (isRowExpanded ? 'expanded' : 'collapsed'));
    }, 25);
  });

  function formatHotkeyHuman(spec) {
    if (!spec) return '';
    return spec
      .replace(/Control|Ctrl/gi, 'Ctrl')
      .replace(/Shift/gi, 'Shift')
      .replace(/Alt/gi, 'Alt')
      .replace(/Key([A-Z])/gi, '$1')
      .replace(/Digit([0-9])/gi, '$1')
      .replace(/Backquote/gi, '`')
      .replace(/Space/gi, 'Space')
      .replace(/Pause/gi, 'Pause')
      .replace(/\+/g, ' + ');
  }

  function applyWidgetConfig(cfg) {
    if (!cfg) return;
    if (cfg.widget_scale !== undefined) {
      applyWidgetScale(cfg.widget_scale);
    }
    const playBtn = root ? root.querySelector('#tts-widget-play') : null;
    if (playBtn && cfg.hotkey_tts_read) {
      playBtn.title = `Озвучить / Пауза (${formatHotkeyHuman(cfg.hotkey_tts_read)})`;
    }
    const trBtn = root ? root.querySelector('#tts-btn-translate') : null;
    if (trBtn && cfg.hotkey_tts_translate) {
      trBtn.title = `Переводить перед чтением (${formatHotkeyHuman(cfg.hotkey_tts_translate)})`;
    }
    if (expandedRow) {
      const btns = expandedRow.querySelectorAll('button');
      if (btns[0] && cfg.hotkey_ocr) {
        btns[0].title = `Распознавание текста OCR (${formatHotkeyHuman(cfg.hotkey_ocr)})`;
      }
    }
  }

  // Взаимодействие с Tauri (Отправка и прием)
  if (window.__TAURI__) {
    const { invoke } = window.__TAURI__.core;
    const { listen, emit } = window.__TAURI__.event;

    invoke('load_config').then(applyWidgetConfig).catch(() => {});
    listen('config-updated', (e) => {
      if (e.payload) applyWidgetConfig(e.payload);
    });

    listen('custom-drag-ended', (e) => {
      if (e.payload && typeof e.payload.x === 'number' && typeof e.payload.y === 'number') {
        persistWidgetPos(e.payload.x, e.payload.y);
      }
    });

    // Нативные события входа/выхода курсора из интерактивной капсулы (от потока hit-test в Rust)
    listen('cursor-entered-region', () => {
      if (collapseDebounceTimer) {
        clearTimeout(collapseDebounceTimer);
        collapseDebounceTimer = null;
      }
    });

    listen('cursor-left-region', () => {
      if (collapseDebounceTimer) clearTimeout(collapseDebounceTimer);
      collapseDebounceTimer = setTimeout(() => {
        collapseWidget();
      }, 120);
    });

    // Сразу запрашиваем установленные голоса при загрузке
    invoke('get_installed_voices').then((voices) => {
      if (root && root.updateState) {
        root.updateState({ installedVoices: voices });
      }
    }).catch(()=>{});

    // Останавливаем анимации и blur при скрытии окна виджета
    document.addEventListener('visibilitychange', () => {
      if (document.hidden) document.body.classList.add('window-hidden');
    });
    listen('window-visibility', (event) => {
      const vis = !!(event && event.payload && event.payload.visible);
      document.body.classList.toggle('window-hidden', !vis);
    });

    // При показе окна принудительно переприменяем позицию и регион кликов после завершения анимаций DWM
    listen('widget-shown', async () => {
      document.body.classList.remove('window-hidden');
      emit('widget-mode-changed', 2);
      if (!isPositionInitialized) {
        await initPosition();
      }
      setTimeout(() => {
        const isRowVisible = expandedRow && !expandedRow.classList.contains('hidden');
        const isCollapsed = widgetContainer && widgetContainer.classList.contains('hover-collapsed');
        if (isCollapsed) {
          updateClickRegion('hover_collapsed');
        } else {
          updateClickRegion(isRowVisible ? 'expanded' : 'collapsed');
        }
      }, 100);
    });

    // Слушаем клики из UI компонента
    root.addEventListener('tts-widget-event', async (e) => {
      const { action, ...payload } = e.detail;
      
      // Отправляем в главное окно
      if (action === 'play' || action === 'force_play' || action === 'pause' || action === 'stop') {
        await emit('tts-state-sync', { action });
      } else if (action === 'setting') {
        // VoiceCore ожидает action: 'settings' в событии tts-state-sync
        await emit('tts-state-sync', { action: 'settings', settings: payload });
      }
    });

    // Мгновенный отклик кнопки Play (режим ожидания стартового буфера с миганием) прямо по нажатию глобального хоткея Ctrl+Shift / Ctrl+Alt
    const activateImmediatePlayState = () => {
      if (root && root.updateState) {
        root.updateState({ isPlaying: true, isPaused: false, isPrebuffering: true, percentBuffered: 4, percentPlayed: 0 });
      }
      if (widgetContainer && widgetContainer.classList.contains('hover-collapsed') && hoveredPlayWhileCollapsed) {
        widgetContainer.classList.add('stop-peek');
        updateClickRegion('hover_collapsed');
      }
    };
    listen('tts-action-read', activateImmediatePlayState);
    listen('tts-action-translate', activateImmediatePlayState);

    // Слушаем прилетающие обновления из главного окна
    listen('tts-state-sync', (event) => {
      if (event.payload) {
        const p = event.payload;
        if (p.action === 'play') {
          root.updateState({
            isPlaying: true,
            isPaused: false,
            isPrebuffering: p.isPrebuffering !== undefined ? !!p.isPrebuffering : false,
            bufferedChars: p.bufferedChars,
            targetBufferChars: p.targetBufferChars
          });
          if (widgetContainer && widgetContainer.classList.contains('hover-collapsed') && hoveredPlayWhileCollapsed) {
            widgetContainer.classList.add('stop-peek');
            updateClickRegion('hover_collapsed');
          }
        } else if (p.action === 'prebuffering') {
          root.updateState({
            isPlaying: true,
            isPaused: false,
            isPrebuffering: true,
            bufferedChars: p.bufferedChars,
            targetBufferChars: p.targetBufferChars
          });
          if (widgetContainer && widgetContainer.classList.contains('hover-collapsed') && hoveredPlayWhileCollapsed) {
            widgetContainer.classList.add('stop-peek');
            updateClickRegion('hover_collapsed');
          }
        } else if (p.action === 'force_play') {
          root.updateState({ isPlaying: true, isPaused: false, isPrebuffering: false });
        } else if (p.action === 'pause') {
          root.updateState({ isPlaying: false, isPaused: true, isPrebuffering: false });
          if (widgetContainer && widgetContainer.classList.contains('hover-collapsed') && hoveredPlayWhileCollapsed) {
            widgetContainer.classList.add('stop-peek');
            updateClickRegion('hover_collapsed');
          }
        } else if (p.action === 'stop') {
          root.updateState({ isPlaying: false, isPaused: false, isPrebuffering: false });
          if (widgetContainer && widgetContainer.classList.contains('stop-peek')) {
            widgetContainer.classList.remove('stop-peek');
            updateClickRegion('hover_collapsed');
          }
        } else if (p.action === 'progress') {
          root.updateState({
            percentBuffered: p.percentBuffered,
            percentPlayed: p.percentPlayed,
            isPrebuffering: p.isPrebuffering,
            bufferedChars: p.bufferedChars,
            targetBufferChars: p.targetBufferChars
          });
        } else if (p.action === 'settings' || p.action === 'setting') {
          root.updateState(p.settings || p);
        }
      }
    });

    // Инициализация тумблеров через WindowToggleManager (DRY)
    const togglesContainer = document.getElementById('widget-toggles-container');
    if (togglesContainer && window.WindowToggleManager) {
      togglesContainer.innerHTML = 
        WindowToggleManager.renderToggle('toggle-capsule-widget', 'mic', 'Капсула (ИИ-ввод):\n0: Выключено\n1: Только хоткеи\n2: Все включено') +
        WindowToggleManager.renderToggle('toggle-widget-widget', 'record_voice_over', 'Виджет озвучки:\n0: Выключено\n1: Только хоткеи\n2: Все включено') +
        WindowToggleManager.renderToggle('toggle-ocr-widget', 'screenshot_region', 'Перевод экрана OCR:\n0: Выключено\n1: Только хоткеи\n2: Все включено') +
        WindowToggleManager.renderToggle('toggle-layout-widget', 'keyboard', 'Смена раскладки клавиатуры:\n0: Выключено\n1: Только хоткеи\n2: Автозамена на лету');

      WindowToggleManager.initToggle('toggle-capsule-widget', 'capsule');
      WindowToggleManager.initToggle('toggle-widget-widget', 'widget');
      WindowToggleManager.initToggle('toggle-ocr-widget', 'ocr');
      WindowToggleManager.initToggle('toggle-layout-widget', 'layout');
    }
  }
});

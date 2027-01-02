function getInvoke() {
  const fn = window.__TAURI__?.core?.invoke || window.__TAURI_INTERNALS__?.invoke;
  if (!fn) {
    throw new Error('Tauri IPC 接口未注入（请检查 withGlobalTauri 配置）');
  }
  return fn;
}

const invoke = (cmd, args) => getInvoke()(cmd, args);

window.addEventListener('error', (ev) => {
  toast(`界面错误：${ev.message || ev.error}`, true);
});
window.addEventListener('unhandledrejection', (ev) => {
  toast(`操作异常：${ev.reason}`, true);
});

const PAGE_TITLES = {
  overview: '服务总览',
  desktop: '桌面版',
  plugins: '插件管理',
  compat: '兼容豁免',
  patches: '补丁与 MCP',
  updates: '版本与备份',
  remote: '远程连接',
  settings: '启动设置',
  storage: '数据与路径',
  diagnostics: '诊断与日志',
  sessions: '会话记录',
};

const state = {
  cfg: null,
  overview: null,
  plugins: [],
  pluginFilter: 'all',
  pluginBusy: false,
  checkingAll: false,
  busyPluginKeys: new Set(),
  selectedPlugins: new Set(),
  activePlugin: null,
  sessions: [],
  activeSession: null,
  healthReport: null,
  history: [],
  activeHistory: null,
  desktopUpdateInfo: null,
  patchData: null,
};

const $ = (id) => document.getElementById(id);

function esc(s) {
  return String(s ?? '')
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;');
}

let toastTimer = null;
function toast(msg, isErr = false) {
  const el = $('toast');
  el.textContent = msg;
  el.classList.toggle('err', isErr);
  el.classList.add('show');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.remove('show'), isErr ? 5500 : 3200);
}

function showModal({ title, message, input = false, defaultValue = '', confirmText = '确定' }) {
  return new Promise((resolve) => {
    $('modalTitle').textContent = title;
    $('modalMessage').textContent = message;
    const inp = $('modalInput');
    inp.style.display = input ? 'block' : 'none';
    inp.value = defaultValue;
    $('modalConfirm').textContent = confirmText;
    $('modalBackdrop').classList.add('open');
    const close = (val) => {
      $('modalBackdrop').classList.remove('open');
      $('modalConfirm').onclick = null;
      $('modalCancel').onclick = null;
      resolve(val);
    };
    $('modalConfirm').onclick = () => close(input ? inp.value.trim() : true);
    $('modalCancel').onclick = () => close(null);
  });
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    toast('已复制到剪贴板');
  } catch {
    toast('复制失败', true);
  }
}

function applyThemeAndGlass(cfg) {
  document.documentElement.dataset.theme = cfg.Theme === 'light' ? 'light' : 'dark';
  document.documentElement.classList.toggle('no-glass', !cfg.LiquidGlass);
  $('brandMark').classList.toggle('animated', Boolean(cfg.AnimateBrand));
}

function switchPage(page) {
  document.querySelectorAll('.nav-item').forEach((b) => b.classList.toggle('active', b.dataset.page === page));
  document.querySelectorAll('.page').forEach((s) => s.classList.toggle('active', s.id === `page-${page}`));
  $('breadcrumb').textContent = `工作空间 / ${PAGE_TITLES[page] || page}`;
  if (page === 'overview') refreshOverview();
  if (page === 'desktop') refreshDesktop();
  if (page === 'plugins') loadPlugins();
  if (page === 'compat') refreshCompat();
  if (page === 'patches') refreshPatches();
  if (page === 'updates') refreshUpdates();
  if (page === 'remote') refreshRemote();
  if (page === 'settings') loadSettingsForm();
  if (page === 'storage') refreshStorage();
  if (page === 'diagnostics') refreshDiagnosticsLog();
  if (page === 'sessions') refreshSessions();
}

/* ==================== Overview ==================== */
let overviewInFlight = false;
async function refreshOverview() {
  if (overviewInFlight) return;
  overviewInFlight = true;
  try {
    const ov = await invoke('get_overview');
    state.overview = ov;
    $('versionText').textContent = `v${ov.app_version}`;
    const s = ov.service;
    const dotClass = s.running ? (s.owned ? 'ok' : 'warn') : '';
    $('sidebarDot').className = `dot ${dotClass}`;
    $('sidebarStatus').textContent = s.running ? (s.owned ? 'Web 运行中' : '外部 DSH 运行中') : 'Web 已停止';
    $('ovDot').className = `dot lg ${dotClass}`;
    $('ovSvcState').textContent = s.running ? (s.owned ? '运行中' : '外部占用') : '已停止';
    $('ovSvcFoot').textContent = s.running ? `端口 ${s.port} · PID ${s.pid}` : `端口 ${s.port} 未监听`;
    $('ovKernel').textContent = ov.kernel_version || '未找到';
    $('ovProfiles').textContent = ov.kernel_error || ov.profile_summary;
    $('ovDesktop').textContent = ov.desktop.state;
    $('ovDeskFoot').textContent = `${ov.desktop.version || '未知'} · ${ov.desktop.process_count} 进程`;
    $('ovLocalUrl').textContent = s.local_url;
    $('ovRemoteUrl').textContent = s.remote_url;
    $('ovBind').textContent = s.bind || (state.cfg?.Mode === 'local' ? '127.0.0.1' : '自动选择网卡');
    $('ovLogBox').textContent = ov.log_tail || '暂无输出';
    $('btnSvcForceStop').style.display = s.running && !s.owned && s.foreign_is_dsh ? 'inline-flex' : 'none';

    const alerts = [];
    if (ov.orphan_locks?.length) {
      alerts.push(`<div class="alert err"><span>发现 ${ov.orphan_locks.length} 个孤儿锁文件（可能导致启动卡死）</span><button class="btn sm secondary" id="ovCleanLocksBtn">立即清理</button></div>`);
    }
    if (ov.pending_recoveries > 0) {
      alerts.push(`<div class="alert warn"><span>有 ${ov.pending_recoveries} 个待恢复/中断的维护任务锁定了后续维护</span><button class="btn sm secondary" id="ovGoUpdatesBtn">前往处理</button></div>`);
    }
    if (s.relay_rate_limited) {
      alerts.push(`<div class="alert warn"><span>检测到官方 relay 限流日志（relay lease failed / rate-limited），请等待 2–5 分钟后重启</span></div>`);
    }
    $('overviewAlerts').innerHTML = alerts.join('');
    if ($('ovCleanLocksBtn')) $('ovCleanLocksBtn').onclick = async () => {
      try { toast(await invoke('clean_orphan_locks_cmd')); refreshOverview(); } catch (e) { toast(String(e), true); }
    };
    if ($('ovGoUpdatesBtn')) $('ovGoUpdatesBtn').onclick = () => switchPage('updates');
  } catch (e) {
    toast(`刷新总览失败：${e}`, true);
  } finally {
    overviewInFlight = false;
  }
}

async function runSvcAction(action, force = false) {
  try {
    toast(await invoke('service_action', { action, forceForeign: force }));
    refreshOverview();
  } catch (e) {
    toast(String(e), true);
    refreshOverview();
  }
}

/* ==================== Desktop ==================== */
async function refreshDesktop() {
  try {
    const st = await invoke('get_desktop_status');
    $('deskState').textContent = st.state;
    $('deskProcs').textContent = `${st.process_count} 进程`;
    $('deskVersion').textContent = st.version || '—';
    $('deskLedger').textContent = `看板锁：${st.task_ledger_owner}`;
    const rows = await invoke('get_profile_comparison');
    const onlyDiff = $('cmpOnlyDiff').checked;
    const filtered = onlyDiff ? rows.filter((r) => r.diff) : rows;
    $('cmpBody').innerHTML = filtered.length
      ? filtered.map((r) => `
        <tr title="${esc(r.detail)}">
          <td><div class="cell-title">${esc(r.name)}</div></td>
          <td class="mono">${esc(r.web_version)}</td>
          <td class="mono">${esc(r.desktop_version)}</td>
          <td><span class="badge ${r.diff ? 'warn' : 'ok'}">${esc(r.state)}</span></td>
        </tr>`).join('')
      : '<tr><td colspan="4" class="muted">没有差异</td></tr>';
  } catch (e) { toast(`刷新桌面状态失败：${e}`, true); }
}

/* ==================== Plugins ==================== */
function pluginKey(p) {
  return `${p.profile}:${p.name}`;
}

function setPluginProgress(visible, msg = '', percent = 0) {
  const wrap = $('plugProgress');
  if (!wrap) return;
  wrap.style.display = visible ? 'block' : 'none';
  if (visible) {
    $('plugProgressMsg').textContent = msg;
    const pct = Math.max(0, Math.min(100, Math.round(percent)));
    $('plugProgressPct').textContent = `${pct}%`;
    $('plugProgressFill').style.width = `${pct}%`;
  }
}

function setPluginBusy(busy) {
  state.pluginBusy = busy;
  ['btnPlugRefresh', 'btnPlugInstall'].forEach((id) => {
    if ($(id)) $(id).disabled = busy;
  });
  if ($('btnPlugCheck')) $('btnPlugCheck').disabled = busy || state.checkingAll;
  renderPlugins();
}

function pluginSortRank(p) {
  if (p.is_builtin_bundle) return p.enabled_in_bundles ? 5 : 9;
  if (p.has_update && p.can_select && !p.kernel_blocked) return 0;
  if (p.kernel_blocked || p.source_issue || p.check_error) return 1;
  if (p.has_update) return 2;
  if (p.is_exempt) return 3;
  if (p.is_local) return 4;
  if (p.is_git) return 6;
  if (p.is_core) return 8;
  if (p.is_indirect) return 10;
  return 7;
}

function mergeUpdatedPluginIntoState(updated) {
  const k = pluginKey(updated);
  const idx = state.plugins.findIndex((x) => pluginKey(x) === k);
  if (idx >= 0) state.plugins[idx] = updated;
  else state.plugins.push(updated);
  if (state.activePlugin && pluginKey(state.activePlugin) === k) {
    state.activePlugin = updated;
  }
}

async function loadPlugins() {
  try {
    const profiles = await invoke('get_profiles');
    const prevMap = new Map(state.plugins.map((p) => [pluginKey(p), p]));
    state.plugins = [];
    const sel = $('plugProfile');
    const oldProfile = sel.value || 'web';
    sel.innerHTML = profiles.map((p) => `<option value="${esc(p.name)}">${esc(p.name)}</option>`).join('')
      + (profiles.length > 1 ? '<option value="all">全部 Profile</option>' : '');
    if (oldProfile === 'all' && profiles.length > 1) sel.value = 'all';
    else sel.value = profiles.some((p) => p.name === oldProfile) ? oldProfile : (profiles.some((p) => p.name === 'web') ? 'web' : (profiles[0]?.name || 'web'));

    for (const pr of profiles) {
      for (const p of pr.plugins) {
        // 若后端缓存尚未命中而当前会话内存已有最新结果，补充合并
        const old = prevMap.get(pluginKey(p));
        if (!p.checked_at && old && old.checked_at && old.installed === p.installed && old.spec === p.spec) {
          Object.assign(p, {
            latest: old.latest, detail: old.detail, target_version: old.target_version,
            target_commit: old.target_commit, check_error: old.check_error,
            target_kernel_range: old.target_kernel_range, target_kernel_satisfied: old.target_kernel_satisfied,
            latest_kernel_range: old.latest_kernel_range, latest_kernel_satisfied: old.latest_kernel_satisfied,
            remote_identity_verified: old.remote_identity_verified,
            status_label: old.status_label, has_update: old.has_update, can_update: old.can_update,
            can_advance: old.can_advance, can_select: old.can_select, kernel_blocked: old.kernel_blocked,
            declaration_restricted: old.declaration_restricted, checked_at: old.checked_at,
          });
        }
        state.plugins.push(p);
      }
    }
    renderPlugins();
  } catch (e) { toast(`读取插件失败：${e}`, true); }
}

async function runPluginCheck(profileName, silent = false) {
  if (state.checkingAll || state.pluginBusy) return;
  state.checkingAll = true;
  if ($('btnPlugCheck')) {
    $('btnPlugCheck').disabled = true;
    $('btnPlugCheck').textContent = '检查中…';
  }
  const includeIndirect = Boolean($('plugShowIndirect')?.checked);
  setPluginProgress(true, `正在极速检查 ${profileName} 直装插件…`, 5);
  try {
    const res = await invoke('check_plugins_remote', { profileName, includeIndirect });
    for (const updated of res.plugins) {
      mergeUpdatedPluginIntoState(updated);
    }
    setPluginProgress(false);
    if (!silent) {
      toast(`检查完成（${res.summary.count} 项）：可更新 ${res.summary.updates} · 失败 ${res.summary.failed}`);
    } else if (res.summary.updates > 0) {
      toast(`发现 ${res.summary.updates} 个插件有新版`);
    }
  } catch (e) {
    setPluginProgress(false);
    toast(String(e), true);
  } finally {
    state.checkingAll = false;
    if ($('btnPlugCheck')) {
      $('btnPlugCheck').disabled = state.pluginBusy;
      $('btnPlugCheck').textContent = '极速检查全部';
    }
    renderPlugins();
  }
}

async function checkSinglePluginRow(p, quietIfUpToDate = false) {
  const key = pluginKey(p);
  if (state.busyPluginKeys.has(key)) return null;
  state.busyPluginKeys.add(key);
  renderPlugins();
  try {
    const updated = await invoke('check_single_plugin_cmd', {
      profileName: p.profile,
      packageName: p.name,
    });
    mergeUpdatedPluginIntoState(updated);
    if (updated.check_error) {
      toast(`${updated.name} 检查失败：${updated.check_error}`, true);
    } else if (updated.has_update) {
      toast(`${updated.name} 发现新版：${updated.installed || '—'} → ${updated.latest}`);
    } else if (!quietIfUpToDate) {
      toast(`${updated.name}：${updated.detail || `当前 ${updated.installed} 已是最新`}`);
    }
    return updated;
  } catch (e) {
    toast(String(e), true);
    return null;
  } finally {
    state.busyPluginKeys.delete(key);
    renderPlugins();
  }
}

async function toggleSinglePluginBundle(p) {
  const key = pluginKey(p);
  if (state.busyPluginKeys.has(key) || state.pluginBusy) return;
  const nextEnabled = !p.enabled_in_bundles;
  state.busyPluginKeys.add(key);
  renderPlugins();
  try {
    const msg = await invoke('toggle_plugin_bundle_cmd', {
      profileName: p.profile,
      packageName: p.name,
      enabled: nextEnabled,
    });
    toast(msg);
    await loadPlugins();
  } catch (e) {
    toast(String(e), true);
  } finally {
    state.busyPluginKeys.delete(key);
    renderPlugins();
  }
}

async function updateSinglePluginRow(p) {
  if (state.pluginBusy) return;
  let target = p;
  // 若该插件尚未检查过远端版本，先单插件极速检查（~0.2 秒），避免盲停服务
  if (target.latest === '未检查' || target.latest === '检查失败' || !target.latest) {
    const checked = await checkSinglePluginRow(target, true);
    if (!checked || checked.check_error) return;
    target = checked;
  }
  if (target.kernel_blocked) {
    toast(`${target.name} 目标版本受当前内核版本限制，请先点击该行「豁免」或升级内核`, true);
    return;
  }
  if (!target.has_update && !target.source_issue) {
    toast(`${target.name} 当前 ${target.installed} 已是最新版本，无需重启或重装`);
    return;
  }
  const ok = await showModal({
    title: `单独更新 ${target.name}`,
    message: `确定在 ${target.profile} 中单独更新 ${target.name}？\n版本：${target.installed || '—'} → ${target.latest}${target.can_advance ? `\n声明将更新为：${target.advance_declaration}` : ''}`,
    confirmText: '立即更新',
  });
  if (!ok) return;
  setPluginBusy(true);
  setPluginProgress(true, `正在单独更新 ${target.name}…`, 25);
  try {
    const msg = await invoke('update_single_plugin_cmd', {
      profileName: target.profile,
      packageName: target.name,
      explicitSpec: null,
    });
    setPluginProgress(false);
    toast(msg);
    await loadPlugins();
  } catch (e) {
    setPluginProgress(false);
    toast(String(e), true);
  } finally {
    setPluginBusy(false);
  }
}

function profileAllItems() {
  const pr = $('plugProfile').value || 'web';
  return state.plugins.filter((p) => pr === 'all' || p.profile === pr);
}

function profilePlugins() {
  const showIndirect = $('plugShowIndirect')?.checked;
  const f = state.pluginFilter || 'all';
  return profileAllItems().filter((p) => {
    if (!showIndirect && p.is_indirect && f !== 'indirect') return false;
    // 在「全部直装」视图仅展示已启用的官方内置插件；切到「官方内置开关」可查看并开启全部 18 个官方内置插件
    if (f === 'all' && p.is_builtin_bundle && !p.enabled_in_bundles) return false;
    return true;
  });
}

function filteredPlugins() {
  const q = $('plugSearch').value.trim().toLowerCase();
  const f = state.pluginFilter || 'all';
  const base = f === 'builtin' ? profileAllItems() : profilePlugins();
  const list = base.filter((p) => {
    if (q && !(`${p.name} ${p.display_title || ''} ${p.source_label} ${p.installed} ${p.latest} ${p.spec}`.toLowerCase().includes(q))) return false;
    if (f === 'builtin') return p.is_builtin_bundle;
    if (f === 'updatable') return p.can_select;
    if (f === 'has-update') return p.has_update && !p.is_builtin_bundle;
    if (f === 'pinned') return p.is_pinned;
    if (f === 'local') return p.is_local;
    if (f === 'core') return p.is_core && !p.is_builtin_bundle;
    if (f === 'issue') return Boolean(p.source_issue || p.check_error || p.kernel_blocked);
    if (f === 'exempt') return p.is_exempt;
    if (f === 'indirect') return p.is_indirect;
    return true;
  });
  return list.sort((a, b) => {
    const r = pluginSortRank(a) - pluginSortRank(b);
    return r !== 0 ? r : (a.display_title || a.name).localeCompare(b.display_title || b.name);
  });
}

function updatablePluginsInCurrentProfile() {
  return profileAllItems().filter((p) => !p.is_indirect && !p.is_core && !p.is_builtin_bundle && p.has_update && p.can_select && !p.kernel_blocked);
}

function renderPlugins() {
  const allInProfile = profileAllItems();
  const list = filteredPlugins();
  const updAll = updatablePluginsInCurrentProfile();
  const issueCnt = allInProfile.filter((p) => !p.is_indirect && (p.source_issue || p.check_error || p.kernel_blocked)).length;
  const builtinItems = allInProfile.filter((p) => p.is_builtin_bundle);
  const builtinEnabledCnt = builtinItems.filter((p) => p.enabled_in_bundles).length;
  const pr = $('plugProfile').value || 'web';

  if ($('cntUpd')) $('cntUpd').textContent = String(allInProfile.filter((p) => !p.is_indirect && !p.is_builtin_bundle && p.has_update).length);
  if ($('cntIssue')) $('cntIssue').textContent = String(issueCnt);
  if ($('cntBuiltin')) $('cntBuiltin').textContent = `${builtinEnabledCnt}/${builtinItems.length}`;

  const selValid = state.plugins.filter((p) => state.selectedPlugins.has(pluginKey(p)) && p.can_select);
  const latestCheckedSample = allInProfile.find((p) => p.checked_at)?.checked_at;
  $('pluginStatText').textContent = `当前 ${pr} · 显示 ${list.length} 项 · 官方内置已开 ${builtinEnabledCnt} 项 · 可更新 ${updAll.length} 项${latestCheckedSample ? ` · 最近检查 ${latestCheckedSample}` : ' · 按需单行或极速检查'}`;

  const btnAll = $('btnPlugUpdateAll');
  if (btnAll) {
    btnAll.disabled = state.pluginBusy || updAll.length === 0;
    btnAll.textContent = updAll.length > 0 ? `一键更新全部 (${updAll.length})` : '一键更新全部';
  }
  const btnSync = $('btnPlugUpdateAndSync');
  if (btnSync) {
    const showSync = pr === 'web';
    btnSync.style.display = showSync ? 'inline-flex' : 'none';
    btnSync.disabled = state.pluginBusy || updAll.length === 0;
    btnSync.textContent = updAll.length > 0 ? `更新并同步桌面 (${updAll.length})` : '更新并同步桌面';
  }
  const btnSel = $('btnPlugUpdateSel');
  if (btnSel) {
    btnSel.disabled = state.pluginBusy || selValid.length === 0;
    btnSel.textContent = `更新所选 (${selValid.length})`;
  }

  $('plugBody').innerHTML = list.length ? list.map((p) => {
    const key = pluginKey(p);
    const rowBusy = state.busyPluginKeys.has(key);
    const checked = state.selectedPlugins.has(key) ? 'checked' : '';
    const active = state.activePlugin && pluginKey(state.activePlugin) === key ? 'selected' : '';
    const disabledCls = (p.can_toggle_bundle && !p.enabled_in_bundles) ? 'row-disabled' : '';
    const updCls = (!p.is_builtin_bundle && p.has_update && p.can_select && !p.kernel_blocked) ? 'row-update' : '';
    const rowCls = `${active} ${updCls} ${disabledCls}`.trim();

    let badgeCls = 'ok';
    if (p.is_builtin_bundle) {
      badgeCls = p.enabled_in_bundles ? 'ok' : '';
    } else if (p.source_issue || p.check_error || p.kernel_blocked) {
      badgeCls = 'err';
    } else if (p.has_update) {
      badgeCls = 'blue';
    } else if (p.latest === '未检查') {
      badgeCls = '';
    } else if (p.is_exempt) {
      badgeCls = 'warn';
    }

    const titleHtml = p.display_title
      ? `<div class="cell-title">${esc(p.display_title)}<span class="pkg-id-tag">${esc(p.name)}</span></div>`
      : `<div class="cell-title">${esc(p.name)}</div>`;

    const subParts = [];
    if (pr === 'all') subParts.push(esc(p.profile));
    subParts.push(esc(p.source_label));
    if (!p.is_builtin_bundle) subParts.push(`声明 ${esc(p.spec)}`);
    if (p.checked_at) subParts.push(`检查 ${esc(p.checked_at)}`);

    const verHtml = p.is_builtin_bundle
      ? `<span class="mono muted">${esc(p.installed || '内置')}</span>`
      : (p.has_update && p.latest && !['未检查', '检查失败', 'npm 未发布'].includes(p.latest)
          ? `<span class="mono">${esc(p.installed || '—')}</span><span class="ver-arrow">→</span><span class="mono ver-new">${esc(p.latest)}</span>`
          : `<span class="mono">${esc(p.installed || '—')}</span>${p.latest && p.latest !== p.installed && p.latest !== '未检查' ? `<div class="cell-sub mono">${esc(p.latest)}</div>` : ''}`);

    const statusBadges = [`<span class="badge ${badgeCls}">${esc(p.status_label)}</span>`];
    if (!p.is_builtin_bundle && p.can_toggle_bundle && !p.enabled_in_bundles) {
      statusBadges.push('<span class="badge warn">已停用</span>');
    }
    if (p.is_exempt) {
      statusBadges.push('<span class="badge warn">已豁免</span>');
    }

    const actions = [];
    if (p.is_builtin_bundle) {
      const btnCls = p.enabled_in_bundles ? 'ghost' : 'primary';
      const label = rowBusy ? '切换…' : (p.enabled_in_bundles ? '停用' : '启用');
      actions.push(`<button class="btn xs ${btnCls} row-toggle" data-key="${esc(key)}" ${rowBusy || state.pluginBusy ? 'disabled' : ''}>${label}</button>`);
    } else if (p.is_indirect) {
      actions.push(`<span class="muted small">随 ${esc(p.owner_name)}</span>`);
    } else if (p.is_core) {
      if (p.can_toggle_bundle) {
        const label = rowBusy ? '切换…' : (p.enabled_in_bundles ? '停用' : '启用');
        actions.push(`<button class="btn xs ghost row-toggle" data-key="${esc(key)}" ${rowBusy || state.pluginBusy ? 'disabled' : ''}>${label}</button>`);
      } else {
        actions.push('<span class="muted small">跟随内核</span>');
      }
    } else {
      // 第三方 / 本地 / Git 直装插件：完整的单插件独立操作组
      actions.push(`<button class="btn xs ghost row-check" data-key="${esc(key)}" ${rowBusy || state.pluginBusy ? 'disabled' : ''} title="仅检查此插件远端版本">${rowBusy ? '检查…' : '查新版'}</button>`);

      if (p.kernel_blocked && p.latest && !['未检查', '检查失败', 'npm 未发布'].includes(p.latest)) {
        actions.push(`<button class="btn xs secondary row-exempt" data-key="${esc(key)}" ${state.pluginBusy ? 'disabled' : ''} title="写入 compatibility.json 豁免当前内核">豁免</button>`);
      } else if (!p.is_local || p.can_advance) {
        const hasKnownUpd = p.has_update && p.can_select;
        const updClsBtn = hasKnownUpd ? 'primary' : 'secondary';
        const updLabel = hasKnownUpd ? (p.can_advance ? `升 ${esc(p.latest)}` : '更新') : '更新';
        actions.push(`<button class="btn xs ${updClsBtn} row-update" data-key="${esc(key)}" ${rowBusy || state.pluginBusy ? 'disabled' : ''} title="单独检查并更新此插件">${updLabel}</button>`);
      }

      actions.push(`<button class="btn xs ghost row-spec" data-key="${esc(key)}" ${state.pluginBusy ? 'disabled' : ''} title="指定安装版本或 Git 引用">版本…</button>`);

      if (p.can_toggle_bundle) {
        actions.push(`<button class="btn xs ghost row-toggle" data-key="${esc(key)}" ${rowBusy || state.pluginBusy ? 'disabled' : ''} title="在 dsh.profile.bundles 中单独启用或停用，不卸载依赖">${p.enabled_in_bundles ? '停用' : '启用'}</button>`);
      }

      actions.push(`<button class="btn xs danger-ghost row-uninstall" data-key="${esc(key)}" ${state.pluginBusy ? 'disabled' : ''} title="彻底卸载此插件">卸载</button>`);
    }

    return `<tr class="${rowCls}" data-key="${esc(key)}" title="${esc(p.description)}">
      <td><input type="checkbox" class="plug-chk" data-key="${esc(key)}" ${p.can_select ? '' : 'disabled'} ${checked} /></td>
      <td>${titleHtml}<div class="cell-sub">${subParts.join(' · ')}</div></td>
      <td>${verHtml}</td>
      <td>${statusBadges.join('')}</td>
      <td><div class="cell-actions">${actions.join('')}</div></td>
    </tr>`;
  }).join('') : `<tr><td colspan="5" class="muted" style="text-align:center;padding:24px">没有符合条件的插件</td></tr>`;

  const findByKey = (k) => state.plugins.find((x) => pluginKey(x) === k);

  $('plugBody').querySelectorAll('tr[data-key]').forEach((tr) => {
    tr.onclick = (ev) => {
      if (ev.target.closest('button, input')) return;
      state.activePlugin = findByKey(tr.dataset.key) || null;
      updatePluginButtons();
      $('plugBody').querySelectorAll('tr').forEach((r) => r.classList.toggle('selected', r === tr));
    };
  });
  $('plugBody').querySelectorAll('.plug-chk').forEach((chk) => {
    chk.onchange = () => {
      if (chk.checked) state.selectedPlugins.add(chk.dataset.key);
      else state.selectedPlugins.delete(chk.dataset.key);
      renderPlugins();
    };
  });
  $('plugBody').querySelectorAll('.row-check').forEach((btn) => {
    btn.onclick = async (ev) => {
      ev.stopPropagation();
      const p = findByKey(btn.dataset.key);
      if (p) await checkSinglePluginRow(p, false);
    };
  });
  $('plugBody').querySelectorAll('.row-toggle').forEach((btn) => {
    btn.onclick = async (ev) => {
      ev.stopPropagation();
      const p = findByKey(btn.dataset.key);
      if (p) await toggleSinglePluginBundle(p);
    };
  });
  $('plugBody').querySelectorAll('.row-update').forEach((btn) => {
    btn.onclick = async (ev) => {
      ev.stopPropagation();
      const p = findByKey(btn.dataset.key);
      if (p) await updateSinglePluginRow(p);
    };
  });
  $('plugBody').querySelectorAll('.row-spec').forEach((btn) => {
    btn.onclick = async (ev) => {
      ev.stopPropagation();
      const p = findByKey(btn.dataset.key);
      if (!p || state.pluginBusy) return;
      const val = await showModal({
        title: `单独指定版本 · ${p.name}`,
        message: `为 ${p.profile} 中的 ${p.name} 输入精确版本、范围或 github:owner/repo#ref：`,
        input: true,
        defaultValue: p.spec,
        confirmText: '安装此版本',
      });
      if (!val) return;
      setPluginBusy(true);
      setPluginProgress(true, `正在为 ${p.name} 安装指定版本 ${val}…`, 30);
      try {
        toast(await invoke('update_single_plugin_cmd', {
          profileName: p.profile,
          packageName: p.name,
          explicitSpec: val,
        }));
        setPluginProgress(false);
        await loadPlugins();
      } catch (e) {
        setPluginProgress(false);
        toast(String(e), true);
      } finally {
        setPluginBusy(false);
      }
    };
  });
  $('plugBody').querySelectorAll('.row-uninstall').forEach((btn) => {
    btn.onclick = async (ev) => {
      ev.stopPropagation();
      const p = findByKey(btn.dataset.key);
      if (!p || state.pluginBusy) return;
      const ok = await showModal({
        title: '单独卸载插件',
        message: `确定从 ${p.profile} 彻底卸载 ${p.name}？（会自动备份并清理 dsh.profile.bundles 登记）`,
        confirmText: '卸载',
      });
      if (!ok) return;
      setPluginBusy(true);
      setPluginProgress(true, `正在从 ${p.profile} 卸载 ${p.name}…`, 35);
      try {
        toast(await invoke('uninstall_plugin_cmd', { profileName: p.profile, packageName: p.name }));
        setPluginProgress(false);
        if (state.activePlugin && pluginKey(state.activePlugin) === pluginKey(p)) {
          state.activePlugin = null;
        }
        state.selectedPlugins.delete(pluginKey(p));
        await loadPlugins();
      } catch (e) {
        setPluginProgress(false);
        toast(String(e), true);
      } finally {
        setPluginBusy(false);
      }
    };
  });
  $('plugBody').querySelectorAll('.row-exempt').forEach((btn) => {
    btn.onclick = async (ev) => {
      ev.stopPropagation();
      const p = findByKey(btn.dataset.key);
      if (!p) return;
      const ver = p.target_kernel_satisfied === false ? p.target_version : p.latest;
      const k = await showModal({
        title: '添加内核豁免',
        message: `为 ${p.name}@${ver} (${p.profile}) 添加当前内核豁免：`,
        input: true,
        defaultValue: p.kernel_version,
        confirmText: '豁免',
      });
      if (!k) return;
      try {
        toast(await invoke('add_exemption_cmd', { profileName: p.profile, packageKey: `${p.name}@${ver}`, kernelVersion: k }));
        await checkSinglePluginRow(p, true);
      } catch (e) { toast(String(e), true); }
    };
  });
  updatePluginButtons();
}

async function runBatchPluginUpdate(targets, syncDesktop, confirmMsg) {
  if (!targets.length || state.pluginBusy) return;
  const ok = await showModal({
    title: syncDesktop ? '更新并同步桌面版' : '批量更新插件',
    message: confirmMsg,
    confirmText: syncDesktop ? '更新并同步' : '开始更新',
  });
  if (!ok) return;
  setPluginBusy(true);
  setPluginProgress(true, `准备更新 ${targets.length} 个插件（单次备份与重启）…`, 5);
  try {
    const msg = syncDesktop
      ? await invoke('update_plugins_and_sync_cmd', { targets })
      : await invoke('update_plugins_cmd', { targets, explicitSpec: null, advance: null });
    state.selectedPlugins.clear();
    setPluginProgress(false);
    toast(msg);
    await loadPlugins();
    await runPluginCheck($('plugProfile').value || 'web', true);
  } catch (e) {
    setPluginProgress(false);
    toast(String(e), true);
  } finally {
    setPluginBusy(false);
  }
}

function updatePluginButtons() {
  const p = state.activePlugin;
  $('plugDetail').textContent = p
    ? p.description.replaceAll('\n', ' · ')
    : '支持单插件独立查新版、更新、启用/停用、改版本与卸载；检查结果持久缓存，切页无需等待全量刷新';
}

/* ==================== Compat Exemptions ==================== */
async function refreshCompat() {
  try {
    const list = await invoke('list_exemptions_cmd');
    $('compatBody').innerHTML = list.length
      ? list.map((e) => `<tr>
          <td>${esc(e.profile)}</td>
          <td class="mono">${esc(e.package_key)}</td>
          <td class="mono">${esc(e.runtimes.join(', '))}</td>
          <td><span class="badge ${e.covers_current_kernel ? 'ok' : 'err'}">${e.covers_current_kernel ? '已覆盖当前内核' : '已过期'}</span></td>
          <td><button class="btn sm danger-ghost compat-del" data-profile="${esc(e.profile)}" data-key="${esc(e.package_key)}">移除</button></td>
        </tr>`).join('')
      : '<tr><td colspan="5" class="muted">暂无豁免记录</td></tr>';
    $('compatBody').querySelectorAll('.compat-del').forEach((b) => {
      b.onclick = async () => {
        try {
          toast(await invoke('remove_exemption_cmd', { profileName: b.dataset.profile, packageKey: b.dataset.key, kernelVersion: null }));
          refreshCompat();
        } catch (err) { toast(String(err), true); }
      };
    });
  } catch (e) { toast(`读取豁免失败：${e}`, true); }
}

/* ==================== Patches & MCP ==================== */
async function refreshPatches() {
  try {
    const data = await invoke('get_patch_overview');
    state.patchData = data;
    const card = (label, st) => {
      const cls = st.level === '错误' ? 'err' : st.level === '注意' ? 'warn' : 'ok';
      return `<div class="metric-card">
        <div class="metric-label">${label} Overlay Patch</div>
        <div class="metric-value row"><span class="dot lg ${cls}"></span><span>${esc(st.level)}</span></div>
        <div class="metric-foot">${esc(st.entry_count)} 个条目 ${st.duplicates.length ? '· 重复 ' + esc(st.duplicates.join(',')) : ''}</div>
      </div>`;
    };
    $('patchStatusCards').innerHTML =
      card('全局', data.global_status) + card('Web', data.web_status) + card('Desktop', data.desktop_status);

    renderMcpRows(data.mcp_servers.map((s) => ({ server: s, status: s.disabled ? '已禁用' : s.protected ? '已防护' : '待探测', bad_tools: 0, tools: 0 })));
    renderPatchEntries();
  } catch (e) { toast(`读取补丁与 MCP 失败：${e}`, true); }
}

function renderMcpRows(rows) {
  $('mcpBody').innerHTML = rows.length
    ? rows.map((r) => {
        const s = r.server;
        const badges = [];
        if (s.disabled) badges.push('<span class="badge">已禁用</span>');
        else if (s.protected) badges.push('<span class="badge ok">已挂清洗代理</span>');
        else if (r.bad_tools > 0) badges.push(`<span class="badge err">${r.bad_tools}/${r.tools} 工具需清洗</span>`);
        else badges.push(`<span class="badge blue">${esc(r.status)}</span>`);
        if (s.duplicate_name) badges.push('<span class="badge err">重名 serverName</span>');
        if (s.npx_risk) badges.push('<span class="badge warn">npx 孤儿风险</span>');
        return `<tr>
          <td><div class="cell-title">${esc(s.server_name)}</div></td>
          <td class="mono">${esc(s.id)}</td>
          <td class="mono" title="${esc(s.command + ' ' + s.args.join(' '))}">${esc(s.command.split(/[\\/]/).pop())}</td>
          <td>${badges.join('')}</td>
          <td>
            <button class="btn sm ghost mcp-toggle" data-id="${esc(s.id)}" data-dis="${!s.disabled}">${s.disabled ? '启用' : '禁用'}</button>
            ${!s.protected && !s.disabled ? `<button class="btn sm secondary mcp-san" data-id="${esc(s.id)}">插代理</button>` : ''}
            <button class="btn sm danger-ghost mcp-del" data-id="${esc(s.id)}">移除</button>
          </td>
        </tr>`;
      }).join('')
    : '<tr><td colspan="5" class="muted">未配置 stdio MCP server</td></tr>';

  $('mcpBody').querySelectorAll('.mcp-toggle').forEach((b) => {
    b.onclick = async () => {
      try {
        toast(await invoke('toggle_patch_disabled', { scope: 'global', entryId: b.dataset.id, disabled: b.dataset.dis === 'true' }));
        refreshPatches();
      } catch (e) { toast(String(e), true); }
    };
  });
  $('mcpBody').querySelectorAll('.mcp-san').forEach((b) => {
    b.onclick = async () => {
      try {
        toast(await invoke('attach_mcp_sanitizer_cmd', { serverId: b.dataset.id }));
        refreshPatches();
      } catch (e) { toast(String(e), true); }
    };
  });
  $('mcpBody').querySelectorAll('.mcp-del').forEach((b) => {
    b.onclick = async () => {
      const ok = await showModal({ title: '移除 MCP 条目', message: `确定从全局 cordis.patch.yml 移除「${b.dataset.id}」？（会自动备份）`, confirmText: '移除' });
      if (!ok) return;
      try {
        toast(await invoke('remove_patch_entry', { scope: 'global', entryId: b.dataset.id }));
        refreshPatches();
      } catch (e) { toast(String(e), true); }
    };
  });
}

function renderPatchEntries() {
  if (!state.patchData) return;
  const scope = $('patchScopeFilter').value;
  const list = state.patchData.entries.filter((e) => scope === 'all' || e.scope === scope);
  $('patchBody').innerHTML = list.length
    ? list.map((e) => `<tr>
        <td><span class="badge">${esc(e.scope)}</span></td>
        <td class="mono">${esc(e.id || '—')}</td>
        <td class="cell-sub">${esc(e.raw_summary)}</td>
        <td>
          ${e.id ? `<button class="btn sm ghost patch-tgl" data-scope="${esc(e.scope)}" data-id="${esc(e.id)}" data-dis="${!e.disabled}">${e.disabled ? '启用' : '禁用'}</button>` : ''}
          ${e.auto_tunnel !== null && e.id ? `<button class="btn sm secondary patch-tun" data-scope="${esc(e.scope)}" data-id="${esc(e.id)}" data-en="${!e.auto_tunnel}">${e.auto_tunnel ? '关隧道' : '开隧道'}</button>` : ''}
        </td>
      </tr>`).join('')
    : '<tr><td colspan="4" class="muted">没有条目</td></tr>';
  $('patchBody').querySelectorAll('.patch-tgl').forEach((b) => {
    b.onclick = async () => {
      try {
        toast(await invoke('toggle_patch_disabled', { scope: b.dataset.scope, entryId: b.dataset.id, disabled: b.dataset.dis === 'true' }));
        refreshPatches();
      } catch (err) { toast(String(err), true); }
    };
  });
  $('patchBody').querySelectorAll('.patch-tun').forEach((b) => {
    b.onclick = async () => {
      try {
        toast(await invoke('toggle_patch_auto_tunnel', { scope: b.dataset.scope, entryId: b.dataset.id, enabled: b.dataset.en === 'true' }));
        refreshPatches();
      } catch (err) { toast(String(err), true); }
    };
  });
}

/* ==================== Updates & Backups ==================== */
async function refreshUpdates() {
  try {
    const ov = await invoke('get_overview');
    $('updKernelLocal').textContent = `当前内核版本：${ov.kernel_version || '未知'}`;
    const backups = await invoke('list_backups_cmd');
    $('backupSelect').innerHTML = backups.length
      ? backups.map((b) => `<option value="${esc(b.path)}">${esc(b.created.slice(0, 16).replace('T', ' '))} · ${esc(b.label)}</option>`).join('')
      : '<option value="">暂无恢复点</option>';
    const hist = await invoke('list_history_cmd');
    state.history = hist;
    $('histBody').innerHTML = hist.length
      ? hist.map((r) => `<tr data-id="${esc(r.id)}" class="${state.activeHistory?.id === r.id ? 'selected' : ''}">
          <td class="mono">${esc(r.created.slice(0, 16).replace('T', ' '))}</td>
          <td>${esc(r.label)}</td>
          <td><span class="badge ${r.needs_recovery ? 'err' : r.outcome === '完成' ? 'ok' : 'warn'}">${esc(r.needs_recovery ? '待恢复' : r.outcome)}</span></td>
          <td class="cell-sub">${esc(r.stage)}</td>
        </tr>`).join('')
      : '<tr><td colspan="4" class="muted">暂无维护记录</td></tr>';
    $('histBody').querySelectorAll('tr').forEach((tr) => {
      tr.onclick = () => {
        state.activeHistory = state.history.find((r) => r.id === tr.dataset.id) || null;
        $('btnHistRecover').disabled = !state.activeHistory?.needs_recovery;
        $('btnHistDismiss').disabled = !state.activeHistory?.needs_recovery;
        $('histBody').querySelectorAll('tr').forEach((row) => row.classList.toggle('selected', row === tr));
      };
    });
  } catch (e) { toast(`刷新版本与备份失败：${e}`, true); }
}

/* ==================== Remote ==================== */
async function refreshRemote() {
  const ov = state.overview || (await invoke('get_overview'));
  $('remHeroUrl').textContent = ov.service.remote_url;
  const mode = state.cfg?.AccessMode || 'ip';
  document.querySelectorAll('input[name="accessMode"]').forEach((r) => (r.checked = r.value === mode));
  $('remDisplayHost').value = state.cfg?.DisplayHost || '';
  const ts = await invoke('get_tailscale_status');
  $('tsTitle').textContent = ts.title;
  $('tsDetail').textContent = ts.detail;
  $('btnTsAction').textContent = ts.fix_label;
  $('btnTsAction').dataset.action = ts.fix_action;
}

/* ==================== Settings ==================== */
async function loadSettingsForm() {
  const cfg = await invoke('get_config');
  state.cfg = cfg;
  $('cfgGlass').checked = Boolean(cfg.LiquidGlass);
  $('cfgAnimate').checked = Boolean(cfg.AnimateBrand);
  $('cfgLocalOnly').checked = cfg.Mode === 'local';
  $('cfgPort').value = cfg.Port;
  $('cfgRestartAfter').checked = Boolean(cfg.RestartAfterUpdate);
  $('cfgRequirePairing').checked = Boolean(cfg.RequirePairing);
  $('cfgAutoTunnel').checked = Boolean(cfg.AutoTunnel);
  $('cfgCompatPatch').checked = Boolean(cfg.BrowserCompatibilityPatch);
  $('cfgStartTimeout').value = cfg.StartupTimeoutSeconds;
  $('cfgUpdateTimeout').value = cfg.UpdateTimeoutMinutes;

  const ov = await invoke('get_overview');
  const ips = ov.available_ips || [];
  $('cfgBindHost').innerHTML = `<option value="">自动选择网卡</option>` + ips.map((ip) => `<option value="${esc(ip)}">${esc(ip)}</option>`).join('');
  $('cfgBindHost').value = cfg.BindHost || '';
}

/* ==================== Storage ==================== */
async function refreshStorage() {
  const rows = await invoke('get_storage_rows');
  $('storageList').innerHTML = rows.map((r) => `
    <div class="list-item">
      <div class="body">
        <div class="title">${esc(r.name)} ${r.tag ? `<span class="badge blue">${esc(r.tag)}</span>` : ''}</div>
        <div class="desc">${esc(r.desc)}\n<span class="mono">${esc(r.path)}</span></div>
      </div>
      <div class="action-row tight">
        ${r.can_edit ? `<button class="btn sm secondary stg-edit" data-kind="${esc(r.kind)}" data-path="${esc(r.path)}">修改</button>` : ''}
        <button class="btn sm ghost stg-open" data-path="${esc(r.path)}">打开</button>
      </div>
    </div>`).join('');
  $('storageList').querySelectorAll('.stg-open').forEach((b) => (b.onclick = () => invoke('open_target', { target: b.dataset.path })));
  $('storageList').querySelectorAll('.stg-edit').forEach((b) => {
    b.onclick = async () => {
      const picked = await invoke('pick_directory', { initial: b.dataset.path });
      if (!picked) return;
      const cfg = { ...state.cfg };
      if (b.dataset.kind === 'dsh') cfg.DshHome = picked;
      if (b.dataset.kind === 'agents') cfg.AgentsHome = picked;
      if (b.dataset.kind === 'app') cfg.DshAppDir = picked;
      if (b.dataset.kind === 'desktop') cfg.DshDesktopDir = picked;
      state.cfg = await invoke('save_config', { cfg });
      toast('路径已更新');
      refreshStorage();
    };
  });
}

/* ==================== Diagnostics ==================== */
function renderHealth() {
  const rep = state.healthReport;
  if (!rep) return;
  $('healthSummary').textContent = `${rep.summary} · ${rep.checked_at}`;
  $('btnHealthExport').disabled = false;
  const only = $('healthOnlyIssues').checked;
  const list = only ? rep.findings.filter((f) => f.needs_attention) : rep.findings;
  $('healthList').innerHTML = list.length
    ? list.map((f) => {
        const cls = f.level === '错误' ? 'err' : f.level === '注意' ? 'warn' : f.level === '通过' ? 'ok' : '';
        return `<div class="list-item"><div class="body"><div class="title"><span class="badge ${cls}">${esc(f.level)}</span>${esc(f.area)} / ${esc(f.title)}</div><div class="desc">${esc(f.detail)}</div></div></div>`;
      }).join('')
    : '<div class="muted">没有需要处理的问题。</div>';
}

async function refreshDiagnosticsLog() {
  $('diagLogBox').textContent = (await invoke('read_log_tail_cmd')) || '暂无日志';
}

/* ==================== Sessions ==================== */
async function refreshSessions() {
  try {
    const res = await invoke('get_session_history');
    state.sessions = res.items;
    $('sessSummary').textContent = `共 ${res.total} 条，显示最近 ${res.items.length} 条${res.unreadable ? `（${res.unreadable} 条不可读）` : ''}`;
    const workspaces = [...new Set(res.items.map((i) => i.workspace_name))].sort();
    const curWs = $('sessWorkspace').value;
    $('sessWorkspace').innerHTML = '<option value="">全部工作目录</option>' + workspaces.map((w) => `<option value="${esc(w)}">${esc(w)}</option>`).join('');
    $('sessWorkspace').value = workspaces.includes(curWs) ? curWs : '';
    renderSessions();
    $('ovRecentSessions').innerHTML = res.items.slice(0, 6).map((i) => `
      <div class="list-item"><div class="body"><div class="title">${esc(i.title)}</div><div class="desc">${esc(i.workspace_name)} · ${esc(i.updated_text)}</div></div></div>`).join('');
  } catch (e) { toast(`读取会话失败：${e}`, true); }
}

function renderSessions() {
  const q = $('sessSearch').value.trim().toLowerCase();
  const ws = $('sessWorkspace').value;
  const list = state.sessions.filter((i) => {
    if (ws && i.workspace_name !== ws) return false;
    if (q && !(`${i.title} ${i.workspace} ${i.id}`.toLowerCase().includes(q))) return false;
    return true;
  });
  $('sessBody').innerHTML = list.map((i) => `
    <tr data-id="${esc(i.id)}" class="${state.activeSession?.id === i.id ? 'selected' : ''}">
      <td><div class="cell-title">${esc(i.title)}</div><div class="cell-sub">${esc(i.workspace || '无工作目录')}</div></td>
      <td class="mono">${esc(i.updated_text)}</td>
      <td class="mono">${i.turns}</td>
      <td><span class="badge ${i.cached ? 'ok' : ''}">${esc(i.status)}</span></td>
    </tr>`).join('');
  $('sessBody').querySelectorAll('tr').forEach((tr) => {
    tr.onclick = () => {
      state.activeSession = state.sessions.find((i) => i.id === tr.dataset.id) || null;
      $('btnSessCopy').disabled = !state.activeSession;
      $('btnSessOpen').disabled = !state.activeSession;
      $('sessDetail').textContent = state.activeSession ? state.activeSession.directory : '选择会话查看记录路径';
      $('sessBody').querySelectorAll('tr').forEach((r) => r.classList.toggle('selected', r === tr));
    };
  });
}

/* ==================== Wiring ==================== */
function bindEvents() {
  document.querySelectorAll('.nav-item').forEach((b) => (b.onclick = () => switchPage(b.dataset.page)));
  document.querySelectorAll('.tab-btn').forEach((b) => {
    b.onclick = () => {
      document.querySelectorAll('.tab-btn').forEach((x) => x.classList.toggle('active', x === b));
      document.querySelectorAll('.tab-panel').forEach((p) => p.classList.toggle('active', p.id === `tab-${b.dataset.tab}`));
      if (b.dataset.tab === 'ov-sessions' && state.sessions.length === 0) refreshSessions();
    };
  });

  $('btnOpenDshTop').onclick = () => invoke('open_target', { target: 'dsh' });
  $('btnThemeToggle').onclick = async () => {
    const cfg = { ...state.cfg, Theme: state.cfg.Theme === 'dark' ? 'light' : 'dark' };
    state.cfg = await invoke('save_config', { cfg });
    applyThemeAndGlass(state.cfg);
  };

  // Overview
  $('btnSvcStart').onclick = () => runSvcAction('start');
  $('btnSvcRestart').onclick = () => runSvcAction('restart');
  $('btnSvcStop').onclick = () => runSvcAction('stop');
  $('btnSvcForceStop').onclick = async () => {
    const ok = await showModal({ title: '代为停止外部 DSH', message: '将强制终止占着端口的外部 DSH 进程树，是否继续？', confirmText: '停止并接管' });
    if (ok) runSvcAction('stop', true);
  };
  $('btnSvcOpen').onclick = () => invoke('open_target', { target: 'dsh' });
  $('ovLocalUrl').onclick = () => copyText($('ovLocalUrl').textContent);
  $('ovRemoteUrl').onclick = () => copyText($('ovRemoteUrl').textContent);

  // Desktop
  $('btnDeskStart').onclick = async () => { try { toast(await invoke('desktop_action', { action: 'start' })); refreshDesktop(); } catch (e) { toast(String(e), true); } };
  $('btnDeskStop').onclick = async () => { try { toast(await invoke('desktop_action', { action: 'stop' })); refreshDesktop(); } catch (e) { toast(String(e), true); } };
  $('btnDeskRestart').onclick = async () => { try { toast(await invoke('desktop_action', { action: 'restart' })); refreshDesktop(); } catch (e) { toast(String(e), true); } };
  $('btnDeskSync').onclick = async () => {
    const ok = await showModal({ title: '从 Web 同步配置', message: '按条目级三方合并同步第三方插件与配置（完整保留桌面端已开启的机器翻译、代码审查、官方 SSH 等所有 @deepseek-ai/* 官方插件开关与本地改动）。是否开始？', confirmText: '开始同步' });
    if (!ok) return;
    toast('正在同步配置…');
    try { toast(await invoke('desktop_action', { action: 'sync-web' })); refreshDesktop(); } catch (e) { toast(String(e), true); }
  };
  $('btnDeskCheckUpd').onclick = async () => {
    const st = await invoke('check_desktop_update');
    if (st.error) { $('deskUpdateState').textContent = '检查失败'; $('deskUpdateFoot').textContent = st.error; return; }
    state.desktopUpdateInfo = st.latest;
    if (st.update_available && st.latest) {
      $('deskUpdateState').textContent = `发现新版 ${st.latest.version}`;
      $('deskUpdateFoot').textContent = `${Math.round(st.latest.size / 1024 / 1024)} MB`;
      $('btnDeskInstallUpd').disabled = false;
    } else {
      $('deskUpdateState').textContent = '已是最新';
      $('deskUpdateFoot').textContent = st.current_version;
      $('btnDeskInstallUpd').disabled = true;
    }
  };
  $('btnDeskInstallUpd').onclick = async () => {
    if (!state.desktopUpdateInfo) return;
    toast('正在下载并安装官方桌面版…');
    try { toast(await invoke('install_desktop_update', { update: state.desktopUpdateInfo })); refreshDesktop(); } catch (e) { toast(String(e), true); }
  };
  $('cmpOnlyDiff').onchange = refreshDesktop;
  $('btnDeskOpenDir').onclick = () => invoke('open_target', { target: state.cfg.DshDesktopDir });
  $('btnDeskOpenProfile').onclick = () => invoke('open_target', { target: state.overview?.desktop.profile_directory || '' });
  $('btnDeskOpenLogs').onclick = () => invoke('open_target', { target: 'desktop-logs' });
  $('btnDeskOpenCrash').onclick = () => invoke('open_target', { target: 'desktop-crash' }).catch((e) => toast(String(e), true));

  // Plugins
  $('plugSearch').oninput = renderPlugins;
  $('plugShowIndirect').onchange = renderPlugins;
  $('plugProfile').onchange = () => {
    renderPlugins();
  };
  document.querySelectorAll('#plugPills .pill').forEach((pill) => {
    pill.onclick = () => {
      state.pluginFilter = pill.dataset.filter;
      document.querySelectorAll('#plugPills .pill').forEach((x) => x.classList.toggle('active', x === pill));
      renderPlugins();
    };
  });
  $('plugSelectAll').onchange = () => {
    const check = $('plugSelectAll').checked;
    filteredPlugins().filter((p) => p.can_select).forEach((p) => {
      const k = pluginKey(p);
      if (check) state.selectedPlugins.add(k); else state.selectedPlugins.delete(k);
    });
    renderPlugins();
  };
  $('btnPlugRefresh').onclick = () => loadPlugins();
  $('btnPlugCheck').onclick = () => runPluginCheck($('plugProfile').value || 'web', false);
  $('btnPlugUpdateAll').onclick = async () => {
    const targets = updatablePluginsInCurrentProfile();
    const names = targets.map((p) => `· ${p.name}：${p.installed} → ${p.latest}`).join('\n');
    await runBatchPluginUpdate(targets, false, `将一次性更新 ${targets.length} 个插件（1 次备份 + 1 次停启，默认写浮动 ^ 声明）：\n\n${names}`);
  };
  $('btnPlugUpdateAndSync').onclick = async () => {
    const targets = updatablePluginsInCurrentProfile();
    const names = targets.map((p) => `· ${p.name}：${p.installed} → ${p.latest}`).join('\n');
    await runBatchPluginUpdate(targets, true, `将更新 web 端 ${targets.length} 个插件，并自动三方合并同步到桌面版（保留桌面端官方插件开关）：\n\n${names}`);
  };
  $('btnPlugInstall').onclick = async () => {
    const pr = $('plugProfile').value === 'desktop' ? 'desktop' : 'web';
    const spec = await showModal({
      title: `安装插件到 ${pr}`,
      message: '输入 npm 包名（如 dsh-context、@scope/pkg）或 github:owner/repo：',
      input: true,
      defaultValue: '',
      confirmText: '安装',
    });
    if (!spec) return;
    setPluginBusy(true);
    setPluginProgress(true, `正在安装 ${spec} 到 ${pr}…`, 35);
    try {
      const msg = await invoke('install_plugin_cmd', { profileName: pr, specInput: spec });
      setPluginProgress(false);
      toast(msg);
      await loadPlugins();
    } catch (e) {
      setPluginProgress(false);
      toast(String(e), true);
    } finally {
      setPluginBusy(false);
    }
  };
  $('btnPlugUpdateSel').onclick = async () => {
    const chosen = state.plugins.filter((p) => state.selectedPlugins.has(pluginKey(p)) && p.can_select);
    if (!chosen.length) { toast('请先勾选要更新的插件', true); return; }
    const names = chosen.map((p) => `· ${p.name} (${p.profile})`).join('\n');
    await runBatchPluginUpdate(chosen, false, `将一次性更新以下 ${chosen.length} 个插件（固定/范围外自动改为 ^ 浮动声明）：\n\n${names}`);
  };
  $('btnPlugExport').onclick = async () => {
    try {
      const path = await invoke('export_text_file', { defaultName: 'dshpp-plugins.json', content: JSON.stringify(filteredPlugins(), null, 2) });
      toast(`已导出：${path}`);
    } catch (e) { toast(String(e), true); }
  };

  // Compat
  $('btnCompatRefresh').onclick = refreshCompat;
  $('btnCompatRenewWeb').onclick = async () => { try { toast(await invoke('renew_exemptions_cmd', { profileName: 'web', targetKernel: null })); refreshCompat(); } catch (e) { toast(String(e), true); } };
  $('btnCompatRenewDesk').onclick = async () => { try { toast(await invoke('renew_exemptions_cmd', { profileName: 'desktop', targetKernel: null })); refreshCompat(); } catch (e) { toast(String(e), true); } };
  $('btnCompatAdd').onclick = async () => {
    const pr = $('compatAddProfile').value;
    const key = $('compatAddPkg').value.trim();
    const ver = $('compatAddKernel').value.trim();
    if (!key || !ver) { toast('请填写插件@版本与目标内核', true); return; }
    try { toast(await invoke('add_exemption_cmd', { profileName: pr, packageKey: key, kernelVersion: ver })); refreshCompat(); } catch (e) { toast(String(e), true); }
  };

  // Patches & MCP
  $('btnPatchRefresh').onclick = refreshPatches;
  $('patchScopeFilter').onchange = renderPatchEntries;
  $('btnPatchRepairAll').onclick = async () => { try { toast(await invoke('repair_patch_cmd', { scope: 'all' })); refreshPatches(); } catch (e) { toast(String(e), true); } };
  $('btnMcpProbeAll').onclick = async () => {
    toast('正在探测全部 MCP server…');
    try { renderMcpRows(await invoke('probe_mcp_cmd')); toast('探测完成'); } catch (e) { toast(String(e), true); }
  };

  // Updates
  $('btnUpdCheckKernel').onclick = async () => {
    try {
      const [latest, next, alpha] = await invoke('get_remote_dsh_versions');
      $('updKernelRemote').textContent = `正式版 ${latest || '—'} · RC ${next || '—'} · 预览版 ${alpha || '—'}`;
      $('btnUpdStable').disabled = !latest;
      $('btnUpdNext').disabled = !next;
      $('btnUpdAlpha').disabled = !alpha;
    } catch (e) { toast(String(e), true); }
  };
  for (const [id, ch] of [['btnUpdStable', 'latest'], ['btnUpdNext', 'next'], ['btnUpdAlpha', 'alpha']]) {
    $(id).onclick = async () => {
      const ok = await showModal({ title: '升级 DSH 内核', message: `将升级内核到 ${ch} 通道并自动同步官方伴随包（先备份）。是否继续？`, confirmText: '升级' });
      if (!ok) return;
      toast(`正在升级内核（${ch}）…`);
      try { toast(await invoke('update_runtime_cmd', { channel: ch })); refreshUpdates(); } catch (e) { toast(String(e), true); }
    };
  }
  $('btnUpdSyncComp').onclick = async () => { try { toast(await invoke('sync_companions_cmd')); refreshUpdates(); } catch (e) { toast(String(e), true); } };
  $('btnBackupCreate').onclick = async () => { try { const b = await invoke('create_backup_cmd', { label: '手动备份' }); toast(`已创建备份：${b.label}`); refreshUpdates(); } catch (e) { toast(String(e), true); } };
  $('btnBackupRestore').onclick = async () => {
    const path = $('backupSelect').value;
    if (!path) return;
    const ok = await showModal({ title: '恢复备份', message: '将还原该恢复点并重新安装对应依赖，是否继续？', confirmText: '恢复' });
    if (!ok) return;
    try { toast(await invoke('restore_backup_cmd', { backupPath: path })); refreshUpdates(); } catch (e) { toast(String(e), true); }
  };
  $('btnHistRecover').onclick = async () => {
    if (!state.activeHistory) return;
    try { toast(await invoke('recover_maintenance_cmd', { recordId: state.activeHistory.id })); refreshUpdates(); } catch (e) { toast(String(e), true); }
  };
  $('btnHistDismiss').onclick = async () => {
    if (!state.activeHistory) return;
    const ok = await showModal({ title: '标记已失效解锁', message: '不回滚当前依赖，仅解除维护锁定（备份目录保留）。确定继续？', confirmText: '解锁' });
    if (!ok) return;
    try { toast(await invoke('dismiss_recovery_cmd', { recordId: state.activeHistory.id })); refreshUpdates(); } catch (e) { toast(String(e), true); }
  };

  // Remote
  $('btnRemCopy').onclick = () => copyText($('remHeroUrl').textContent);
  $('remHeroUrl').onclick = () => copyText($('remHeroUrl').textContent);
  $('btnRemFw').onclick = async () => { try { toast(await invoke('add_firewall_rule_cmd')); } catch (e) { toast(String(e), true); } };
  document.querySelectorAll('input[name="accessMode"]').forEach((r) => {
    r.onchange = async () => {
      const cfg = { ...state.cfg, AccessMode: r.value, Mode: 'lan' };
      state.cfg = await invoke('save_config', { cfg });
      toast('连接方式已保存（重启服务生效）');
      refreshRemote();
    };
  });
  $('remDisplayHost').onblur = async () => {
    const cfg = { ...state.cfg, DisplayHost: $('remDisplayHost').value.trim() };
    state.cfg = await invoke('save_config', { cfg });
  };
  $('btnTsAction').onclick = async () => {
    const act = $('btnTsAction').dataset.action;
    if (!act) return;
    try { toast(await invoke('tailscale_action_cmd', { action: act })); refreshRemote(); } catch (e) { toast(String(e), true); }
  };

  // Settings
  $('btnCfgSave').onclick = async () => {
    const cfg = {
      ...state.cfg,
      LiquidGlass: $('cfgGlass').checked,
      AnimateBrand: $('cfgAnimate').checked,
      Mode: $('cfgLocalOnly').checked ? 'local' : 'lan',
      BindHost: $('cfgBindHost').value,
      Port: Number($('cfgPort').value) || 3080,
      RestartAfterUpdate: $('cfgRestartAfter').checked,
      RequirePairing: $('cfgRequirePairing').checked,
      AutoTunnel: $('cfgAutoTunnel').checked,
      BrowserCompatibilityPatch: $('cfgCompatPatch').checked,
      StartupTimeoutSeconds: Number($('cfgStartTimeout').value) || 60,
      UpdateTimeoutMinutes: Number($('cfgUpdateTimeout').value) || 15,
    };
    state.cfg = await invoke('save_config', { cfg });
    applyThemeAndGlass(state.cfg);
    toast('设置已保存');
  };

  // Diagnostics
  $('btnHealthRun').onclick = async () => {
    $('healthSummary').textContent = '正在执行本地体检…';
    state.healthReport = await invoke('run_health_cmd');
    renderHealth();
  };
  $('healthOnlyIssues').onchange = renderHealth;
  $('btnHealthCleanLocks').onclick = async () => { try { toast(await invoke('clean_orphan_locks_cmd')); } catch (e) { toast(String(e), true); } };
  $('btnHealthRepairPatch').onclick = async () => { try { toast(await invoke('repair_patch_cmd', { scope: 'all' })); } catch (e) { toast(String(e), true); } };
  $('btnHealthExport').onclick = async () => {
    if (!state.healthReport) return;
    const text = state.healthReport.findings.map((f) => `[${f.level}] ${f.area} / ${f.title}\n${f.detail}`).join('\n\n');
    try { const p = await invoke('export_text_file', { defaultName: 'dshpp-health.txt', content: `${state.healthReport.summary}\n\n${text}` }); toast(`已导出：${p}`); } catch (e) { toast(String(e), true); }
  };
  $('btnLogRefresh').onclick = refreshDiagnosticsLog;
  $('btnLogCopy').onclick = () => copyText($('diagLogBox').textContent);
  $('btnLogStateDir').onclick = () => invoke('open_target', { target: 'state-dir' });

  // Sessions
  $('btnSessRefresh').onclick = refreshSessions;
  $('sessSearch').oninput = renderSessions;
  $('sessWorkspace').onchange = renderSessions;
  $('btnSessCopy').onclick = () => state.activeSession && copyText(state.activeSession.id);
  $('btnSessOpen').onclick = () => state.activeSession && invoke('open_target', { target: state.activeSession.directory });
}

async function init() {
  bindEvents();
  try {
    const listen = window.__TAURI__?.event?.listen;
    if (listen) {
      await listen('plugin-progress', (ev) => {
        const p = ev.payload;
        if (p && p.message) setPluginProgress(true, p.message, p.percent ?? 0);
      });
    }
    state.cfg = await invoke('get_config');
    applyThemeAndGlass(state.cfg);
    await refreshOverview();
  } catch (e) {
    toast(`初始化失败：${e}`, true);
  }
  setInterval(() => {
    if ($('page-overview').classList.contains('active')) refreshOverview();
  }, 6000);
}

init();

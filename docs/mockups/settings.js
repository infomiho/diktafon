//! Settings mock: the window shell (sidebar + pane slot) and the interactive
//! History pane. Panes stay light-DOM HTML composed from the shared `dk-*`
//! components; only History owns enough state (playing track, delete-all
//! confirm, copy flash) to be a component itself.

import { LitElement, html, css } from 'https://esm.sh/lit@3.3.3';
import { reset } from './dk.js?v=8';

const SECTIONS = [
  { id: 'general', label: 'General', icon: '⚙', title: 'General' },
  { id: 'models', label: 'Models', icon: '◈', title: 'Models' },
  { id: 'history', label: 'History', icon: '◷', title: 'History' },
  { id: 'advanced', label: 'Advanced', icon: '▣', title: 'Advanced' },
];

/// A settings window specimen: sidebar chrome plus a slotted pane, so the
/// five window copies share one sidebar instead of five.
export class DkSettingsWindow extends LitElement {
  static properties = { section: { type: String } };
  static styles = css`
    :host {
      width: 720px; height: 500px; background: var(--background); border-radius: 12px;
      display: flex; overflow: hidden; box-shadow: 0 24px 60px rgba(0, 0, 0, 0.6);
      position: relative;
    }
    .sidebar {
      width: 200px; flex-shrink: 0; background: var(--surface-sunken);
      border-right: 1px solid var(--outline); padding: 48px 12px 12px;
      display: flex; flex-direction: column; gap: 6px; position: relative;
    }
    .brand-row { display: flex; align-items: center; gap: 9px; padding: 4px 12px 14px; }
    .brand-row img { width: 32px; height: 18px; }
    .brand-row span {
      font-family: 'Chakra Petch', sans-serif; font-size: 16px; font-weight: 600;
      letter-spacing: 0.02em;
    }
    .pane {
      flex: 1; min-width: 0; padding: 32px; display: flex; flex-direction: column;
      overflow-y: auto; scrollbar-width: thin; scrollbar-color: var(--surface-raised) transparent;
    }
    h1 {
      font-family: var(--font-display); font-size: 24px; font-weight: 600;
      line-height: 1.2; letter-spacing: 0.01em; margin: 0;
    }
    .content { margin-top: 32px; display: flex; flex-direction: column; gap: 32px; }
  `;
  render() {
    const title = SECTIONS.find((s) => s.id === this.section)?.title ?? '';
    return html`
      <div class="sidebar">
        <dk-traffic></dk-traffic>
        <div class="brand-row">
          <img src="../../assets/diktafon-mark-flat.svg" width="32" height="18" alt="" />
          <span>diktafon</span>
        </div>
        ${SECTIONS.map(
          (s) => html`<dk-nav-item icon=${s.icon} ?active=${s.id === this.section}>${s.label}</dk-nav-item>`,
        )}
      </div>
      <div class="pane">
        <h1>${title}</h1>
        <div class="content"><slot></slot></div>
      </div>
    `;
  }
}
customElements.define('dk-settings-window', DkSettingsWindow);

/// The configured languages, in the order a rerun offers them, with the
/// models a rerun in that language goes through.
const LANGUAGES = [
  { code: 'en', name: 'English', models: 'Cohere Nano' },
  { code: 'hr', name: 'Croatian', models: 'Dictate HR 1 + Polisher HR 1' },
];

/// Demo dictations: `audio` true has a clip, `'missing'` had one, false never did.
/// `lang` is the language it was dictated in; `reruns` holds what a rerun in
/// each language returns, falling back to the original text.
const HISTORY = [
  {
    day: 'Today',
    rows: [
      {
        time: '10:41',
        lang: 'en',
        text: "A sutra audacity, pentasty, I'm sastanax filippum, oko code review. Podsjeti me pola sata prije.",
        audio: true,
        reruns: {
          hr: 'Sutra u 10:15 imam sastanak s Filipom oko code reviewa. Podsjeti me pola sata prije.',
        },
      },
      {
        time: '10:37',
        lang: 'en',
        text: 'Where we kind of have the jobs refactor in PR 1. Then we do this: isolated groups refactor in PR 2, and then we add the managed processes and anodamone removal in PR 3. How does that sound? How would that look like?',
        audio: true,
        rerun: {
          lang: 'en',
          text: 'Where we kind of have the jobs refactor in PR 1. Then we do this: isolated groups refactor in PR 2, and then we add the managed processes and a daemon removal in PR 3. How does that sound? How would that look like?',
        },
      },
      {
        time: '09:31',
        lang: 'en',
        text: 'Compare that to the dark background we have here.',
        audio: true,
        working: true,
      },
      {
        time: '09:28',
        lang: 'en',
        text: "It doesn't really look good when there is a light background behind it. This leads me to believe that maybe we shouldn't be doing so much transparency.",
        audio: false,
      },
    ],
  },
  {
    day: 'Yesterday',
    rows: [
      {
        time: '16:20',
        lang: 'hr',
        text: 'Danas sam deployao novu verziju backenda na staging. Pull request je prošao sve testove, ali code review još čeka Tomislava.',
        audio: true,
      },
      {
        time: '14:02',
        lang: 'en',
        text: "Penguin Enterprises' flagship Master 3000 utilizes a proprietary cryo-resistant polymer blend rated for continuous operation at temperatures down to minus 60 degrees.",
        audio: 'missing',
      },
    ],
  },
];

/// The History pane: day-grouped rows with play, rerun, copy, and delete.
/// Delete removes the whole dictation, transcript and clip together. Each
/// row is tagged with the language it was dictated in, and a rerun asks for
/// the language first. `scenario` freezes the top row: `menu` with the rerun
/// menu open, `rerun` with its Croatian rerun landed.
export class DkHistory extends LitElement {
  static properties = {
    scenario: { type: String },
    _menu: { state: true },
    _days: { state: true },
    _playing: { state: true },
    _copied: { state: true },
    _notice: { state: true },
  };
  static styles = css`
    .search {
      height: 40px; border: 1px solid var(--outline); border-radius: 6px;
      display: flex; align-items: center; padding: 0 12px; background: var(--surface);
      font-size: 15px; color: var(--faint); margin-bottom: 20px;
    }
    .hlist { display: flex; flex-direction: column; gap: 6px; }
    .hday { font-size: 13px; font-weight: 500; color: var(--muted); margin: 20px 0 4px; }
    .hday:first-child { margin-top: 0; }
    .hrow {
      display: flex; align-items: flex-start; gap: 14px;
      padding: 13px 14px; margin: 0 -14px; border-radius: 8px;
    }
    .hrow:hover { background: var(--surface-raised); }
    .hspine {
      width: 40px; flex-shrink: 0; display: flex; flex-direction: column;
      align-items: flex-start; gap: 6px; padding-top: 1px;
    }
    .htime { font-size: 13px; color: var(--faint); font-variant-numeric: tabular-nums; }
    .rerun-anchor { position: relative; }
    .rerun-anchor dk-menu { position: absolute; top: 32px; left: 0; z-index: 1; width: 200px; }
    .menu-note { font-size: 12px; color: var(--faint); }
    .hmain { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 8px; }
    .htext {
      font-size: 15px; line-height: 1.5; color: var(--on-surface);
      display: -webkit-box; -webkit-line-clamp: 2; -webkit-box-orient: vertical; overflow: hidden;
    }
    .hactions { display: flex; gap: 2px; }
    .hbtn:active { transform: scale(0.96); }
    .rcard {
      margin-top: 8px; padding: 12px 14px; border-radius: 8px;
      background: var(--surface); border: 1px solid var(--outline);
      display: flex; flex-direction: column; gap: 8px;
    }
    .ractions { display: flex; gap: 2px; }
    .rfoot { display: flex; align-items: center; justify-content: space-between; gap: 12px; }
    .rtext { font-size: 15px; line-height: 1.5; color: var(--on-surface); }
    .chg {
      background: color-mix(in srgb, var(--status-ok) 22%, transparent);
      border-radius: 3px; padding: 0 1px;
    }
    .rcap { font-size: 13px; color: var(--faint); display: flex; align-items: center; gap: 8px; }
    .skel { display: flex; flex-direction: column; gap: 8px; margin-top: 8px; }
    .skel i {
      display: block; height: 14px; border-radius: 4px;
      background: var(--surface-raised);
      animation: skel-pulse 1200ms ease-in-out infinite;
    }
    .skel i:last-child { width: 55%; }
    @keyframes skel-pulse {
      0%, 100% { opacity: 1; }
      50% { opacity: 0.45; }
    }
    @media (prefers-reduced-motion: reduce) {
      .skel i { animation: none; }
    }
    .hnotice { font-size: 13px; color: var(--on-surface-muted); padding: 12px 2px 0; }
  `;
  constructor() {
    super();
    this.scenario = '';
    this._menu = null;
    this._days = structuredClone(HISTORY);
    this._playing = null;
    this._copied = null;
    this._notice = null;
  }
  _rowId(day, ix) {
    return `${day}:${ix}`;
  }
  willUpdate(changed) {
    if (!changed.has('scenario')) return;
    const top = this._days[0].rows[0];
    if (this.scenario === 'menu') this._menu = this._rowId(this._days[0].day, 0);
    if (this.scenario === 'rerun') top.rerun = { lang: 'hr', text: top.reruns.hr };
  }
  _toggleMenu(day, ix) {
    const id = this._rowId(day, ix);
    this._menu = this._menu === id ? null : id;
  }
  /// Rerun the clip in the chosen language, through that language's models.
  _rerunIn(day, ix, lang) {
    this._menu = null;
    const row = this._days.find((g) => g.day === day)?.rows[ix];
    if (!row) return;
    delete row.rerun;
    row.working = true;
    this.requestUpdate();
    setTimeout(() => {
      row.working = false;
      row.rerun = { lang, text: row.reruns?.[lang] ?? row.text };
      this.requestUpdate();
    }, 1200);
  }
  _rerunMenu(row, day, ix) {
    return html`<dk-menu label="Rerun in">
      ${LANGUAGES.map(
        (language) => html`<dk-menu-item @click=${() => this._rerunIn(day, ix, language.code)}>
          Rerun in ${language.name}
          ${language.code === row.lang ? html`<span slot="trailing" class="menu-note">used</span>` : ''}
        </dk-menu-item>`,
      )}
    </dk-menu>`;
  }
  _togglePlay(day, ix) {
    const id = this._rowId(day, ix);
    this._playing = this._playing === id ? null : id;
  }
  _flashNotice(text) {
    this._notice = text;
    clearTimeout(this._noticeTimer);
    this._noticeTimer = setTimeout(() => {
      this._notice = null;
      this.requestUpdate();
    }, 2500);
  }
  _deleteEntry(day, ix) {
    // Delete means the whole entry: transcript and clip go together. Row
    // indices shift underneath playback, so any delete stops the player.
    const group = this._days.find((g) => g.day === day);
    if (!group || !group.rows[ix]) {
      this._flashNotice('Audio file already gone.');
      return;
    }
    group.rows.splice(ix, 1);
    this._days = this._days.filter((g) => g.rows.length > 0);
    this._playing = null;
    this._flashNotice('Dictation deleted.');
    this.requestUpdate();
  }
  /// Word-level diff of the rerun against the original: returns tokens with
  /// a flag for rerun-side words the original does not have, so differences
  /// pop without reading both texts twice.
  _diffTokens(orig, rerun) {
    const a = orig.split(/\s+/);
    const b = rerun.split(/\s+/);
    const lcs = Array.from({ length: a.length + 1 }, () => new Array(b.length + 1).fill(0));
    for (let i = a.length - 1; i >= 0; i--) {
      for (let j = b.length - 1; j >= 0; j--) {
        lcs[i][j] =
          a[i] === b[j] ? lcs[i + 1][j + 1] + 1 : Math.max(lcs[i + 1][j], lcs[i][j + 1]);
      }
    }
    const out = [];
    let i = 0;
    let j = 0;
    while (i < a.length && j < b.length) {
      if (a[i] === b[j]) {
        out.push({ text: b[j], changed: false });
        i++;
        j++;
      } else if (lcs[i + 1][j] >= lcs[i][j + 1]) {
        i++;
      } else {
        out.push({ text: b[j], changed: true });
        j++;
      }
    }
    while (j < b.length) {
      out.push({ text: b[j], changed: true });
      j++;
    }
    return out;
  }
  _acceptRerun(day, ix) {
    const group = this._days.find((g) => g.day === day);
    const target = group && group.rows[ix];
    if (target && target.rerun) {
      try {
        navigator.clipboard.writeText(target.rerun.text);
      } catch {
        // Clipboard needs a gesture or secure context; the notice covers it.
      }
      delete target.rerun;
      this._flashNotice('Rerun accepted. Copied to clipboard.');
      this.requestUpdate();
    }
  }
  _rejectRerun(day, ix) {
    const group = this._days.find((g) => g.day === day);
    const target = group && group.rows[ix];
    if (target && target.rerun) {
      delete target.rerun;
      this.requestUpdate();
    }
  }
  _rerunCard(row, day, ix) {
    const tokens = this._diffTokens(row.text, row.rerun.text);
    return html`<div class="rcard">
      <div class="rtext">${tokens.map(
        (t) => (t.changed ? html`<span class="chg">${t.text}</span> ` : html`${t.text} `),
      )}</div>
      <div class="rfoot">
        <div class="rcap">
          <dk-tag sunken>${row.rerun.lang.toUpperCase()}</dk-tag>
          ${LANGUAGES.find((language) => language.code === row.rerun.lang).models}
        </div>
        <div class="ractions">
          <dk-icon-btn icon="accept" label="Accept rerun" accent @click=${() =>
            this._acceptRerun(day, ix)}></dk-icon-btn>
          <dk-icon-btn
            icon="reject"
            label="Reject rerun"
            danger
            @click=${() => this._rejectRerun(day, ix)}
          ></dk-icon-btn>
        </div>
      </div>
    </div>`;
  }
  _copy(day, ix) {
    const id = this._rowId(day, ix);
    this._copied = id;
    clearTimeout(this._copyTimer);
    this._copyTimer = setTimeout(() => {
      if (this._copied === id) {
        this._copied = null;
        this.requestUpdate();
      }
    }, 1500);
  }
  _rowButtons(row, day, ix) {
    const id = this._rowId(day, ix);
    const playing = this._playing === id;
    const buttons = [];
    if (row.audio === true) {
      buttons.push(html`<dk-icon-btn
        icon=${playing ? 'pause' : 'play'}
        label=${playing ? 'Pause playback' : 'Play recording'}
        ?active=${playing}
        @click=${() => this._togglePlay(day, ix)}
      ></dk-icon-btn>`);
      buttons.push(html`<span class="rerun-anchor">
        <dk-icon-btn
          icon="retranscribe"
          label="Rerun in a language"
          ?active=${this._menu === id}
          @click=${() => this._toggleMenu(day, ix)}
        ></dk-icon-btn>
        ${this._menu === id ? this._rerunMenu(row, day, ix) : ''}
      </span>`);
    }
    buttons.push(html`<dk-icon-btn
      icon="copy"
      label="Copy dictation"
      ?active=${this._copied === id}
      @click=${() => this._copy(day, ix)}
    ></dk-icon-btn>`);
    buttons.push(html`<dk-icon-btn
      icon="trash"
      label="Delete dictation"
      danger
      @click=${() => this._deleteEntry(day, ix)}
    ></dk-icon-btn>`);
    return buttons;
  }
  render() {
    return html`
      <div class="search">Search 108 dictations</div>
      <div class="hlist">
        ${this._days.map(
          (group) => html`
            <div class="hday">${group.day}</div>
            ${group.rows.map(
              (row, ix) => html`
                <div class="hrow">
                  <div class="hspine">
                    <span class="htime">${row.time}</span>
                    <dk-tag sunken>${row.lang.toUpperCase()}</dk-tag>
                  </div>
                  <div class="hmain">
                    <div class="htext">${row.text}</div>
                    <div class="hactions">${this._rowButtons(row, group.day, ix)}</div>
                    ${row.working
                      ? html`<div class="rcard">
                          <div class="rcap">Retranscribing…</div>
                          <div class="skel"><i></i><i></i></div>
                        </div>`
                      : ''}
                    ${row.rerun && !row.working ? this._rerunCard(row, group.day, ix) : ''}
                  </div>
                </div>
              `,
            )}
          `,
        )}
      </div>
      ${this._notice ? html`<div class="hnotice">${this._notice}</div>` : ''}
    `;
  }
}
customElements.define('dk-history', DkHistory);

/// Catalog models the Languages specimens draw on: display name, the short
/// name the collapsed row shows, and the download size.
const MODELS = {
  cohereNano: { name: 'Cohere Transcribe 2.0 Nano', short: 'Cohere Nano', mb: 386 },
  dictateHr: { name: 'Diktafon Dictate HR 1', short: 'Dictate HR 1', mb: 837 },
  s1Mini: { name: 'S1-mini by Superwhisper', short: 'S1-mini', mb: 484 },
  polisherHr: { name: 'Diktafon Polisher HR 1', short: 'Polisher HR 1', mb: 578 },
};

const LANGUAGE_PROFILES = {
  en: { code: 'en', name: 'English', transcription: MODELS.cohereNano, polishing: MODELS.s1Mini },
  hr: { code: 'hr', name: 'Croatian', transcription: MODELS.dictateHr, polishing: MODELS.polisherHr },
  de: { code: 'de', name: 'German', transcription: MODELS.cohereNano, polishing: null },
};

/// Each scenario lists the configured languages as `code:state` or
/// `code:state:downloadedMb`. A language whose models are all on disk is
/// `ready`. Only one language downloads at a time, the rest are `waiting`.
const LANGUAGE_SCENARIOS = {
  added: ['en:ready', 'hr:downloading:514'],
  queue: ['en:ready', 'hr:downloading:1090', 'de:waiting'],
  failed: ['en:ready', 'hr:failed:514'],
};

const SIMULATED_MB_PER_TICK = 24;
const SIMULATION_TICK_MS = 120;

function formatSize(mb) {
  return mb >= 1000 ? `${(mb / 1000).toFixed(2)} GB` : `${Math.round(mb)} MB`;
}

function profileModels(profile) {
  return [profile.transcription, profile.polishing].filter(Boolean);
}

function profileTotalMb(profile) {
  return profileModels(profile).reduce((total, model) => total + model.mb, 0);
}

/// Models download one after another, so a model's share of the profile's
/// downloaded megabytes is whatever is left after the models before it.
function modelDownloadedMb(profile, model) {
  let remaining = profile.downloadedMb;
  for (const candidate of profileModels(profile)) {
    const share = Math.min(remaining, candidate.mb);
    if (candidate === model) return share;
    remaining -= share;
  }
  return 0;
}

/// The Languages pane of Settings > Models: one expandable row per language.
/// A language starts downloading its models the moment it is added, and the
/// row reports that until the language is usable.
export class DkLanguages extends LitElement {
  static properties = {
    scenario: { type: String },
    frozen: { type: Boolean },
    collapsed: { type: Boolean },
    _profiles: { state: true },
    _expanded: { state: true },
    _picking: { state: true },
  };
  static styles = [reset, css`
    :host { display: block; }
    .stack { display: flex; flex-direction: column; gap: 20px; }
    .add { position: relative; display: flex; }
    dk-menu { position: absolute; left: 0; bottom: 48px; }
  `];
  constructor() {
    super();
    this.scenario = 'added';
    this.frozen = false;
    this.collapsed = false;
    this._profiles = [];
    this._expanded = null;
    this._picking = false;
  }
  connectedCallback() {
    super.connectedCallback();
    this._profiles = LANGUAGE_SCENARIOS[this.scenario].map((entry) => {
      const [code, state, downloadedMb] = entry.split(':');
      return { ...LANGUAGE_PROFILES[code], state, downloadedMb: Number(downloadedMb ?? 0) };
    });
    const unfinished = this._profiles.find((profile) => profile.state !== 'ready');
    this._expanded = this.collapsed ? null : (unfinished?.code ?? null);
    if (!this.frozen) {
      this._ticker = setInterval(() => this._advanceDownloads(), SIMULATION_TICK_MS);
    }
  }
  disconnectedCallback() {
    super.disconnectedCallback();
    clearInterval(this._ticker);
  }
  _advanceDownloads() {
    const active = this._profiles.find((profile) => profile.state === 'downloading');
    if (active) {
      active.downloadedMb += SIMULATED_MB_PER_TICK;
      if (active.downloadedMb >= profileTotalMb(active)) active.state = 'ready';
    } else {
      const next = this._profiles.find((profile) => profile.state === 'waiting');
      if (next) next.state = 'downloading';
    }
    this.requestUpdate();
  }
  _toggle(code) {
    this._expanded = this._expanded === code ? null : code;
  }
  _retry(profile) {
    const busy = this._profiles.some((other) => other.state === 'downloading');
    profile.state = busy ? 'waiting' : 'downloading';
    this.requestUpdate();
  }
  _remaining() {
    const configured = new Set(this._profiles.map((profile) => profile.code));
    return Object.values(LANGUAGE_PROFILES).filter((profile) => !configured.has(profile.code));
  }
  _add(language) {
    const busy = this._profiles.some((profile) => profile.state === 'downloading');
    const state = busy ? 'waiting' : 'downloading';
    this._profiles = [...this._profiles, { ...language, state, downloadedMb: 0 }];
    this._expanded = language.code;
    this._picking = false;
  }
  _summary(profile) {
    const total = formatSize(profileTotalMb(profile));
    if (profile.state === 'downloading') {
      const percent = Math.floor((profile.downloadedMb / profileTotalMb(profile)) * 100);
      return `Downloading ${percent}% · ${formatSize(profile.downloadedMb)} of ${total}`;
    }
    if (profile.state === 'waiting') return `Waiting to download · ${total}`;
    if (profile.state === 'failed') return 'Download failed. Check your connection.';
    const polishing = profile.polishing ? `+ ${profile.polishing.short}` : '· No polishing';
    return `${profile.transcription.short} ${polishing}`;
  }
  _modelHelp(profile, model) {
    const size = formatSize(model.mb);
    const downloaded = modelDownloadedMb(profile, model);
    if (profile.state === 'ready' || downloaded >= model.mb) return `Size: ${size}`;
    if (profile.state === 'downloading' && downloaded > 0) {
      return `Downloading ${formatSize(downloaded)} of ${size}`;
    }
    if (profile.state === 'failed') return `Not downloaded · ${size}`;
    return `Waiting to download · ${size}`;
  }
  _progress(profile) {
    if (profile.state !== 'downloading') return undefined;
    return (profile.downloadedMb / profileTotalMb(profile)) * 100;
  }
  _body(profile) {
    return html`
      <dk-subsection label="Transcription">
        <dk-field label="Transcription model" help=${this._modelHelp(profile, profile.transcription)}>
          <dk-select value=${profile.transcription.name}></dk-select>
        </dk-field>
      </dk-subsection>
      <dk-subsection label="Polishing" divided>
        ${profile.polishing
          ? html`<dk-field label="Polishing model" help=${this._modelHelp(profile, profile.polishing)}>
              <dk-select value=${profile.polishing.name}></dk-select>
            </dk-field>`
          : html`<dk-notice>${profile.name} is pasted as transcribed. Polishing is not available for this language yet.</dk-notice>`}
      </dk-subsection>
    `;
  }
  _item(profile) {
    const failed = profile.state === 'failed';
    return html`<dk-disclosure
      label=${profile.name}
      summary=${this._summary(profile)}
      tone=${failed ? 'warning' : 'neutral'}
      .progress=${this._progress(profile)}
      ?open=${this._expanded === profile.code}
      @dk-toggle=${() => this._toggle(profile.code)}
    >
      <dk-tag slot="tag">${profile.code.toUpperCase()}</dk-tag>
      ${failed
        ? html`<dk-button slot="action" small @click=${() => this._retry(profile)}>Retry</dk-button>`
        : ''}
      ${this._body(profile)}
    </dk-disclosure>`;
  }
  render() {
    const remaining = this._remaining();
    return html`<div class="stack">
      <dk-control-row
        label="Detect language automatically"
        help="Switches while you speak. Only one language stays in memory at a time."
      >
        <dk-switch on></dk-switch>
      </dk-control-row>
      <dk-disclosure-list>${this._profiles.map((profile) => this._item(profile))}</dk-disclosure-list>
      <div class="add">
        ${this._picking
          ? html`<dk-menu label="Add language">
              ${remaining.map(
                (language) => html`<dk-menu-item @click=${() => this._add(language)}>
                  ${language.name}<dk-tag slot="trailing" sunken>${language.code.toUpperCase()}</dk-tag>
                </dk-menu-item>`,
              )}
            </dk-menu>`
          : ''}
        <dk-button @click=${() => (this._picking = !this._picking && remaining.length > 0)}>Add language</dk-button>
      </div>
    </div>`;
  }
}
customElements.define('dk-languages', DkLanguages);

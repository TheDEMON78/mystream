'use strict';

// Plugin Stream Deck de MyStream (BloopStudio).
//
// Le Stream Deck lance ce plugin et lui parle par une WebSocket locale. Le
// plugin se connecte de son côté à MyStream par le protocole obs-websocket v5
// (Paramètres > Stream Deck dans MyStream), envoie les commandes des touches
// et met les touches à jour à chaque changement (scène à l'antenne, micro
// coupé, live en cours…).

const ACTIONS = {
  scene: 'com.bloopstudio.mystream.scene',
  mute: 'com.bloopstudio.mystream.mute',
  source: 'com.bloopstudio.mystream.source',
  stream: 'com.bloopstudio.mystream.stream',
  record: 'com.bloopstudio.mystream.record',
  transition: 'com.bloopstudio.mystream.transition',
};
const DEFAULTS = { host: '127.0.0.1', port: 4455, password: '' };
// Catégories d'événements d'obs-websocket : scènes, entrées, sorties, éléments de scène, interface.
const SUBSCRIPTIONS = 4 | 8 | 64 | 128 | 1024;

let sd = null; // WebSocket vers le Stream Deck
let pluginUUID = null;
let globals = { ...DEFAULTS };
const keys = new Map(); // context → { action, settings }
// Dernier état et titre envoyés à chaque touche : rien n'est renvoyé s'il n'a pas changé
// (le Stream Deck redessine la touche à chaque envoi).
const shown = new Map(); // context → { state, title }

/* Échanges avec le Stream Deck ---------------------------------------------- */

function sdSend(event, context, payload) {
  if (sd && sd.readyState === WebSocket.OPEN) sd.send(JSON.stringify({ event, context, ...(payload !== undefined ? { payload } : {}) }));
}
function seen(ctx) {
  if (!shown.has(ctx)) shown.set(ctx, {});
  return shown.get(ctx);
}
function setState(ctx, state) {
  const s = seen(ctx);
  if (s.state === state) return;
  s.state = state;
  sdSend('setState', ctx, { state });
}
function setTitle(ctx, title) {
  const s = seen(ctx);
  if (s.title === title) return;
  s.title = title;
  sdSend('setTitle', ctx, { title, target: 0 });
}
const showAlert = (ctx) => sdSend('showAlert', ctx);
const toPI = (ctx, action, payload) => {
  if (sd && sd.readyState === WebSocket.OPEN) sd.send(JSON.stringify({ event: 'sendToPropertyInspector', action, context: ctx, payload }));
};

// Point d'entrée appelé par le Stream Deck.
// eslint-disable-next-line no-unused-vars
function connectElgatoStreamDeckSocket(port, uuid, registerEvent) {
  pluginUUID = uuid;
  sd = new WebSocket(`ws://127.0.0.1:${port}`);
  sd.onopen = () => {
    sd.send(JSON.stringify({ event: registerEvent, uuid }));
    sd.send(JSON.stringify({ event: 'getGlobalSettings', context: uuid }));
  };
  // Le Stream Deck oublie l'affichage envoyé s'il redémarre : tout sera renvoyé.
  sd.onclose = () => shown.clear();
  sd.onmessage = (e) => onStreamDeck(JSON.parse(e.data));
}

async function onStreamDeck(msg) {
  const { event, context, action, payload = {} } = msg;
  switch (event) {
    case 'didReceiveGlobalSettings': {
      const before = JSON.stringify(globals);
      globals = { ...DEFAULTS, ...(payload.settings || {}) };
      if (JSON.stringify(globals) !== before || !obs.socket) obs.connect();
      break;
    }
    case 'willAppear':
      keys.set(context, { action, settings: payload.settings || {} });
      shown.delete(context); // nouvelle page ou profil : la touche est à redessiner
      refreshKey(context);
      break;
    case 'willDisappear':
      keys.delete(context);
      shown.delete(context);
      break;
    case 'didReceiveSettings':
      if (keys.has(context)) keys.get(context).settings = payload.settings || {};
      refreshKey(context);
      break;
    case 'keyDown':
      press(context, action, payload.settings || {}).catch(() => showAlert(context));
      break;
    case 'sendToPlugin':
      onInspector(context, action, payload).catch((e) => toPI(context, action, { error: e.message }));
      break;
    default:
  }
}

/* Connexion à MyStream (obs-websocket v5) --------------------------------------- */

async function sha256Base64(text) {
  const hash = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(text));
  return btoa(String.fromCharCode(...new Uint8Array(hash)));
}

const obs = {
  socket: null,
  ready: false,
  error: 'Connexion à MyStream…',
  pending: new Map(),
  loading: new Map(), // lectures en cours (une seule par source, même pour plusieurs touches)
  seq: 0,
  retry: null,
  state: { program: null, scenes: [], studio: false, mic: null, muted: new Map(), stream: null, record: null, items: new Map() },

  connect() {
    clearTimeout(this.retry);
    if (this.socket) {
      this.socket.onclose = null;
      this.socket.close();
    }
    this.ready = false;
    const ws = new WebSocket(`ws://${globals.host || DEFAULTS.host}:${Number(globals.port) || DEFAULTS.port}`, 'obswebsocket.json');
    this.socket = ws;
    ws.onmessage = (e) => this.onMessage(JSON.parse(e.data));
    ws.onclose = (e) => {
      if (this.socket !== ws) return;
      this.ready = false;
      this.socket = null;
      this.error = e.code === 4009 ? 'Mot de passe refusé par MyStream.' : 'MyStream injoignable : est-il ouvert, avec la télécommande activée ?';
      for (const p of this.pending.values()) p.reject(new Error(this.error));
      this.pending.clear();
      refreshAll();
      // Mot de passe faux : inutile d'insister tant qu'il n'a pas été corrigé.
      if (e.code !== 4009) this.retry = setTimeout(() => this.connect(), 3000);
    };
  },

  async onMessage({ op, d }) {
    if (op === 0) {
      // Hello : on s'identifie, avec le mot de passe si MyStream en demande un.
      const identify = { rpcVersion: 1, eventSubscriptions: SUBSCRIPTIONS };
      if (d.authentication) identify.authentication = await sha256Base64((await sha256Base64(globals.password + d.authentication.salt)) + d.authentication.challenge);
      this.socket.send(JSON.stringify({ op: 1, d: identify }));
    } else if (op === 2) {
      this.ready = true;
      this.error = null;
      await this.loadState().catch(() => {});
      refreshAll();
    } else if (op === 7) {
      const p = this.pending.get(d.requestId);
      if (!p) return;
      this.pending.delete(d.requestId);
      if (d.requestStatus.result) p.resolve(d.responseData || {});
      else p.reject(new Error(d.requestStatus.comment || `Erreur ${d.requestStatus.code}`));
    } else if (op === 5) {
      this.onEvent(d.eventType, d.eventData || {});
    }
  },

  request(requestType, requestData = {}) {
    if (!this.ready) return Promise.reject(new Error(this.error || 'MyStream non connecté.'));
    const requestId = String(++this.seq);
    return new Promise((resolve, reject) => {
      this.pending.set(requestId, { resolve, reject });
      this.socket.send(JSON.stringify({ op: 6, d: { requestType, requestId, requestData } }));
      setTimeout(() => {
        if (this.pending.delete(requestId)) reject(new Error('MyStream ne répond pas.'));
      }, 5000);
    });
  },

  async loadState() {
    const s = this.state;
    const [scenes, studio, stream, record, special] = await Promise.all([this.request('GetSceneList'), this.request('GetStudioModeEnabled'), this.request('GetStreamStatus'), this.request('GetRecordStatus'), this.request('GetSpecialInputs')]);
    s.mic = special.mic1;
    s.program = scenes.currentProgramSceneName;
    s.scenes = scenes.scenes.map((x) => x.sceneName).reverse();
    s.studio = studio.studioModeEnabled;
    s.stream = { active: stream.outputActive, since: Date.now() - (stream.outputDuration || 0) };
    s.record = { active: record.outputActive, since: Date.now() - (record.outputDuration || 0) };
    s.muted.clear();
    s.items.clear();
    // Toutes les touches en même temps (une seule lecture par source).
    const loads = [];
    for (const { action, settings } of keys.values()) {
      if (action === ACTIONS.mute) loads.push(this.loadMute(settings).catch(() => {}));
      if (action === ACTIONS.source) loads.push(this.loadItem(settings).catch(() => {}));
    }
    await Promise.all(loads);
  },

  /** Évite de relire plusieurs fois la même chose en même temps. */
  once(key, load) {
    if (!this.loading.has(key)) this.loading.set(key, load().finally(() => this.loading.delete(key)));
    return this.loading.get(key);
  },

  /** Source audio d'une touche « Couper le son » : celle choisie, sinon le micro. */
  inputOf(settings) {
    return settings.input || this.state.mic;
  },

  async loadMute(settings) {
    const input = this.inputOf(settings);
    if (!input) return;
    await this.once(`mute\n${input}`, async () => {
      const r = await this.request('GetInputMute', { inputName: input });
      this.state.muted.set(input, r.inputMuted);
    });
  },

  async loadItem(settings) {
    if (!settings.scene || !settings.source) return;
    const key = `${settings.scene}\n${settings.source}`;
    await this.once(`item\n${key}`, async () => {
      const { sceneItemId } = await this.request('GetSceneItemId', { sceneName: settings.scene, sourceName: settings.source });
      const r = await this.request('GetSceneItemEnabled', { sceneName: settings.scene, sceneItemId });
      this.state.items.set(key, { id: sceneItemId, enabled: r.sceneItemEnabled });
    });
  },

  onEvent(type, d) {
    const s = this.state;
    switch (type) {
      case 'CurrentProgramSceneChanged':
        s.program = d.sceneName;
        break;
      case 'SceneListChanged':
        s.scenes = d.scenes.map((x) => x.sceneName).reverse();
        break;
      case 'StudioModeStateChanged':
        s.studio = d.studioModeEnabled;
        break;
      case 'InputMuteStateChanged':
        s.muted.set(d.inputName, d.inputMuted);
        break;
      case 'InputNameChanged':
        if (s.muted.has(d.oldInputName)) s.muted.set(d.inputName, s.muted.get(d.oldInputName));
        break;
      case 'StreamStateChanged':
        s.stream = { active: d.outputActive, since: Date.now() };
        break;
      case 'RecordStateChanged':
        s.record = { active: d.outputActive, since: Date.now() };
        break;
      case 'SceneItemEnableStateChanged':
        for (const [key, item] of s.items) if (key.startsWith(`${d.sceneName}\n`) && item.id === d.sceneItemId) item.enabled = d.sceneItemEnabled;
        break;
      default:
        return;
    }
    refreshAll();
  },
};

/* Touches --------------------------------------------------------------------- */

const pad = (n) => String(n).padStart(2, '0');
function duration(since) {
  const s = Math.floor((Date.now() - since) / 1000);
  return s >= 3600 ? `${Math.floor(s / 3600)}:${pad(Math.floor((s % 3600) / 60))}:${pad(s % 60)}` : `${pad(Math.floor(s / 60))}:${pad(s % 60)}`;
}

function refreshKey(ctx) {
  const key = keys.get(ctx);
  if (!key) return;
  const { action, settings } = key;
  const s = obs.state;
  if (!obs.ready) {
    setState(ctx, 0);
    if (action === ACTIONS.stream || action === ACTIONS.record) setTitle(ctx, '');
    return;
  }
  switch (action) {
    case ACTIONS.scene:
      setState(ctx, settings.scene && s.program === settings.scene ? 1 : 0);
      if (settings.showName !== false) setTitle(ctx, settings.scene || '');
      break;
    case ACTIONS.mute: {
      const input = obs.inputOf(settings);
      setState(ctx, input && s.muted.get(input) ? 1 : 0);
      if (input && !s.muted.has(input)) obs.loadMute(settings).then(() => refreshKey(ctx), () => {});
      break;
    }
    case ACTIONS.source: {
      const item = s.items.get(`${settings.scene}\n${settings.source}`);
      setState(ctx, item && item.enabled ? 1 : 0);
      if (!item && settings.scene && settings.source) obs.loadItem(settings).then(() => refreshKey(ctx), () => {});
      break;
    }
    case ACTIONS.stream:
    case ACTIONS.record: {
      const out = action === ACTIONS.stream ? s.stream : s.record;
      setState(ctx, out && out.active ? 1 : 0);
      setTitle(ctx, out && out.active && settings.showTime !== false ? duration(out.since) : '');
      break;
    }
    default:
  }
}

function refreshAll() {
  for (const ctx of keys.keys()) refreshKey(ctx);
}

// Durée du live et de l'enregistrement sur les touches, mise à jour chaque seconde
// (seulement pendant le live ou l'enregistrement).
setInterval(() => {
  if (!obs.ready) return;
  const { stream, record } = obs.state;
  for (const [ctx, { action }] of keys) {
    if ((action === ACTIONS.stream && stream && stream.active) || (action === ACTIONS.record && record && record.active)) refreshKey(ctx);
  }
}, 1000);

async function press(ctx, action, settings) {
  if (!obs.ready) throw new Error(obs.error);
  switch (action) {
    case ACTIONS.scene:
      if (!settings.scene) throw new Error('Aucune scène choisie.');
      await obs.request('SetCurrentProgramScene', { sceneName: settings.scene });
      break;
    case ACTIONS.mute: {
      const input = obs.inputOf(settings);
      if (!input) throw new Error('Aucune source audio.');
      const r = await obs.request('ToggleInputMute', { inputName: input });
      obs.state.muted.set(input, r.inputMuted);
      break;
    }
    case ACTIONS.source: {
      if (!settings.scene || !settings.source) throw new Error('Aucune source choisie.');
      const key = `${settings.scene}\n${settings.source}`;
      // État déjà connu (tenu à jour par les événements) : un seul aller-retour.
      if (!obs.state.items.has(key)) await obs.loadItem(settings);
      let item = obs.state.items.get(key);
      try {
        await obs.request('SetSceneItemEnabled', { sceneName: settings.scene, sceneItemId: item.id, sceneItemEnabled: !item.enabled });
      } catch {
        // Source supprimée puis recréée entre-temps : on relit et on réessaie.
        obs.state.items.delete(key);
        await obs.loadItem(settings);
        item = obs.state.items.get(key);
        await obs.request('SetSceneItemEnabled', { sceneName: settings.scene, sceneItemId: item.id, sceneItemEnabled: !item.enabled });
      }
      item.enabled = !item.enabled;
      break;
    }
    case ACTIONS.stream:
      await obs.request('ToggleStream');
      break;
    case ACTIONS.record:
      await obs.request('ToggleRecord');
      break;
    case ACTIONS.transition:
      if (!obs.state.studio) throw new Error('Le mode studio est désactivé.');
      await obs.request('TriggerStudioModeTransition');
      break;
    default:
  }
  // Toutes les touches (ex. deux touches sur la même source) ; seules celles qui changent sont renvoyées.
  refreshAll();
}

/* Fenêtre de réglages de la touche (Property Inspector) -------------------------------- */

async function onInspector(ctx, action, payload) {
  if (payload.cmd === 'reconnect') {
    obs.connect();
    return;
  }
  if (payload.cmd !== 'lists') return;
  if (!obs.ready) return toPI(ctx, action, { connected: false, error: obs.error });
  const [scenes, inputs, list, special] = await Promise.all([
    obs.request('GetSceneList'),
    obs.request('GetInputList'),
    payload.scene ? obs.request('GetSceneItemList', { sceneName: payload.scene }).catch(() => ({ sceneItems: [] })) : { sceneItems: [] },
    obs.request('GetSpecialInputs').catch(() => ({})),
  ]);
  const sources = list.sceneItems.map((i) => i.sourceName);
  toPI(ctx, action, {
    connected: true,
    scenes: scenes.scenes.map((s) => s.sceneName).reverse(),
    inputs: inputs.inputs.map((i) => i.inputName),
    mic: special.mic1 || null,
    sources,
  });
}

window.connectElgatoStreamDeckSocket = connectElgatoStreamDeckSocket;

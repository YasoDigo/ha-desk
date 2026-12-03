import { writable } from "svelte/store";
import { tn } from "./i18n/core";

export type HaEntity = {
  entity_id: string;
  state: string;
  attributes: Record<string, any>;
};

export type ConnStatus = "disconnected" | "connecting" | "connected" | "auth_failed";

export const status = writable<ConnStatus>("disconnected");
export const entities = writable<Record<string, HaEntity>>({});
export const lastError = writable<string>("");
export const activeUrl = writable<string>("");

type Pending = { resolve: (v: any) => void; reject: (e: Error) => void };

function normalize(input: string): string {
  let u = input.trim().replace(/\/+$/, "");
  if (!/^[a-z]+:\/\//i.test(u)) u = "http://" + u;
  return u;
}

function toWsUrl(base: string): string {
  return base.replace(/^http/i, "ws") + "/api/websocket"; // http -> ws, https -> wss
}

// Açılış + kimlik doğrulama bu sürede bitmezse adres "ulaşılamaz" sayılır ve sıradakine geçilir.
// (Ulaşılamayan bir adrese WebSocket bazen dakikalarca "bağlanıyor"da asılı kalabiliyor.)
const CONNECT_TIMEOUT_MS = 8000;
const PING_EVERY_MS = 30000;
const PING_TIMEOUT_MS = 10000;
// Yedek adresteyken birincil adres bu aralıkla yoklanır; açılınca ona geri dönülür
const PROBE_EVERY_MS = 60000;
const PROBE_TIMEOUT_MS = 5000;

class HaClient {
  private ws: WebSocket | null = null;
  private bases: string[] = [];
  private idx = 0;
  private authed = false;
  private token = "";
  private nextId = 1;
  private pending = new Map<number, Pending>();
  private retry = 0;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private attemptTimer: ReturnType<typeof setTimeout> | null = null;
  private pingTimer: ReturnType<typeof setInterval> | null = null;
  private probeTimer: ReturnType<typeof setInterval> | null = null;
  private probeWs: WebSocket | null = null;
  private wanted = false;

  onRename: ((oldId: string, newId: string) => void) | null = null;

  // Her başarılı bağlantıdan (ve yeniden bağlanmadan) sonra çağrılır; abonelikler buradan kurulur
  onReady: (() => void) | null = null;

  // Kimliğe bağlı olay akışları (ör. mobile_app push, persistent_notification)
  private subs = new Map<number, (ev: any) => void>();

  connect(urls: string[], token: string) {
    this.stop();
    this.bases = urls.map((u) => u.trim()).filter(Boolean).map(normalize);
    if (this.bases.length === 0) {
      lastError.set(tn("ha.noAddress"));
      status.set("disconnected");
      activeUrl.set("");
      return;
    }
    this.token = token.trim();
    this.wanted = true;
    this.retry = 0;
    this.idx = 0;
    lastError.set("");
    this.open();
  }

  // Ayarlardaki "Yeniden bağlan": bağlantıyı kapatıp birincil adresten baştan dener.
  // Daha önce hiç connect() çağrılmadıysa false döner.
  reconnect(): boolean {
    if (this.bases.length === 0 || !this.token) return false;
    this.connect(this.bases, this.token);
    return true;
  }

  // Bekleyen bir yeniden deneme varsa beklemeden şimdi dener (ağ geri geldi, pencere açıldı vb.)
  kick() {
    if (!this.wanted || !this.retryTimer) return;
    clearTimeout(this.retryTimer);
    this.retryTimer = null;
    this.retry = 0;
    this.open();
  }

  disconnect() {
    this.stop();
    status.set("disconnected");
    activeUrl.set("");
  }

  call<T = any>(payload: object): Promise<T> {
    return new Promise((resolve, reject) => {
      if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
        return reject(new Error(tn("ha.notConnected")));
      }
      const id = this.nextId++;
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, ...payload }));
    });
  }

  // Özel bir akışa abone olur; dönen fonksiyon aboneliği kapatır.
  async subscribe(payload: object, handler: (ev: any) => void): Promise<() => void> {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) throw new Error(tn("ha.notConnected"));
    const ws = this.ws;
    const id = this.nextId++;
    this.subs.set(id, handler);
    try {
      await new Promise((resolve, reject) => {
        this.pending.set(id, { resolve, reject });
        ws.send(JSON.stringify({ id, ...payload }));
      });
    } catch (e) {
      this.subs.delete(id);
      throw e;
    }
    return () => {
      if (!this.subs.delete(id)) return;
      this.call({ type: "unsubscribe_events", subscription: id }).catch(() => {});
    };
  }

  callService(
    domain: string,
    service: string,
    entityId?: string,
    data: Record<string, any> = {}
  ) {
    return this.call({
      type: "call_service",
      domain,
      service,
      service_data: data,
      target: entityId ? { entity_id: entityId } : undefined,
    });
  }

  // ---- iç işler ----

  private stop() {
    this.wanted = false;
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    this.teardown();
  }

  private teardown() {
    if (this.attemptTimer) clearTimeout(this.attemptTimer);
    this.attemptTimer = null;
    if (this.pingTimer) clearInterval(this.pingTimer);
    this.pingTimer = null;
    this.stopProbe();
    const ws = this.ws;
    this.ws = null;
    if (ws) {
      ws.onopen = ws.onmessage = ws.onerror = ws.onclose = null;
      try {
        ws.close();
      } catch {}
    }
    for (const p of this.pending.values()) p.reject(new Error(tn("ha.closed")));
    this.pending.clear();
    this.subs.clear();
  }

  private open() {
    // Önceki soket (varsa) tamamen kapansın: iki soket aynı anda yaşarsa birinin
    // kapanışı diğerini düşürüyordu
    this.teardown();
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    this.authed = false;
    status.set("connecting");
    const base = this.bases[this.idx];
    let ws: WebSocket;
    try {
      ws = new WebSocket(toWsUrl(base));
    } catch (e) {
      lastError.set(tn("ha.badAddress", { url: base }));
      this.scheduleRetry();
      return;
    }
    this.ws = ws;
    this.attemptTimer = setTimeout(() => {
      if (this.ws !== ws || this.authed) return;
      lastError.set(tn("ha.timeout", { url: base }));
      this.fail(ws);
    }, CONNECT_TIMEOUT_MS);
    ws.onmessage = (ev) => {
      if (this.ws !== ws) return;
      let msg: any;
      try {
        msg = JSON.parse(ev.data);
      } catch {
        return;
      }
      this.onMessage(msg);
    };
    ws.onerror = () => {
      if (this.ws === ws && !this.authed) lastError.set(tn("ha.cantConnect", { url: base }));
    };
    ws.onclose = () => this.fail(ws);
  }

  // Bu soket bitti: temizle ve (istenmişse) yeniden dene. Aynı soket için birden çok yoldan
  // (kapanış, ping, zaman aşımı) gelse de yalnızca ilki işlenir.
  private fail(ws: WebSocket) {
    if (this.ws !== ws) return;
    this.teardown();
    this.scheduleRetry();
  }

  private scheduleRetry() {
    if (!this.wanted) return;
    if (this.retryTimer) clearTimeout(this.retryTimer);
    status.set("disconnected");
    activeUrl.set("");
    // Bağlantı hiç kurulamadıysa sıradaki adrese geç; kurulup koptuysa baştan (birincil) dene.
    this.idx = this.authed ? 0 : (this.idx + 1) % this.bases.length;
    this.authed = false;
    const wrapped = this.idx === 0;
    const delay = wrapped ? Math.min(30000, 1000 * 2 ** this.retry) : 300;
    if (wrapped) this.retry++;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      this.open();
    }, delay);
  }

  // Yedek adresteyken birincil adresi arada bir yoklar; cevap verirse ona geçer
  private startProbe() {
    this.stopProbe();
    if (this.idx === 0 || this.bases.length < 2) return;
    this.probeTimer = setInterval(() => this.probe(), PROBE_EVERY_MS);
  }

  private stopProbe() {
    if (this.probeTimer) clearInterval(this.probeTimer);
    this.probeTimer = null;
    const p = this.probeWs;
    this.probeWs = null;
    if (p) {
      p.onopen = p.onmessage = p.onerror = p.onclose = null;
      try {
        p.close();
      } catch {}
    }
  }

  private probe() {
    if (this.probeWs || !this.authed || this.idx === 0) return;
    let p: WebSocket;
    try {
      p = new WebSocket(toWsUrl(this.bases[0]));
    } catch {
      return;
    }
    this.probeWs = p;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const done = (ok: boolean) => {
      if (timer) clearTimeout(timer);
      if (this.probeWs !== p) return;
      this.probeWs = null;
      p.onopen = p.onmessage = p.onerror = p.onclose = null;
      try {
        p.close();
      } catch {}
      if (ok && this.wanted && this.authed && this.idx !== 0) {
        this.idx = 0;
        this.retry = 0;
        this.open();
      }
    };
    timer = setTimeout(() => done(false), PROBE_TIMEOUT_MS);
    // HA, kimlik doğrulamadan önce "auth_required" gönderir: bu, sunucunun gerçekten açık olduğunu gösterir
    p.onmessage = (ev) => {
      try {
        done(JSON.parse(ev.data)?.type === "auth_required");
      } catch {
        done(false);
      }
    };
    p.onerror = p.onclose = () => done(false);
  }

  private onMessage(msg: any) {
    switch (msg.type) {
      case "auth_required":
        this.ws?.send(JSON.stringify({ type: "auth", access_token: this.token }));
        break;
      case "auth_ok":
        if (this.attemptTimer) clearTimeout(this.attemptTimer);
        this.attemptTimer = null;
        this.authed = true;
        this.retry = 0;
        lastError.set("");
        activeUrl.set(this.bases[this.idx]);
        status.set("connected");
        if (this.ws) this.afterAuth(this.ws);
        break;
      case "auth_invalid":
        lastError.set(tn("ha.tokenInvalid"));
        this.stop();
        activeUrl.set("");
        status.set("auth_failed");
        break;
      case "result":
      case "pong": {
        const p = this.pending.get(msg.id);
        if (!p) break;
        this.pending.delete(msg.id);
        if (msg.type === "result" && !msg.success) {
          p.reject(
            Object.assign(new Error(msg.error?.message ?? tn("ha.cmdError")), {
              code: msg.error?.code as string | undefined,
            })
          );
        } else {
          p.resolve(msg.result);
        }
        break;
      }
      case "event": {
        const h = this.subs.get(msg.id);
        if (h) {
          try {
            h(msg.event);
          } catch (e) {
            console.error("abonelik hatası", e);
          }
        } else this.onEvent(msg.event);
        break;
      }
    }
  }

  private async afterAuth(ws: WebSocket) {
    try {
      await this.call({ type: "subscribe_events", event_type: "state_changed" });
      await this.call({ type: "subscribe_events", event_type: "entity_registry_updated" });
      const states = await this.call<any[]>({ type: "get_states" });
      if (this.ws !== ws) return;
      const map: Record<string, HaEntity> = {};
      for (const s of states) {
        map[s.entity_id] = { entity_id: s.entity_id, state: s.state, attributes: s.attributes };
      }
      entities.set(map);
    } catch (e) {
      // Soket bu arada kapandıysa yeniden deneme zaten kuruldu
      if (this.ws !== ws) return;
      // İlk veriler alınamadıysa "bağlı" görünüp boş kalmasın: kapatıp yeniden dene
      lastError.set(e instanceof Error ? e.message : String(e));
      this.fail(ws);
      return;
    }

    this.pingTimer = setInterval(async () => {
      if (this.ws !== ws) return;
      let timer: ReturnType<typeof setTimeout> | null = null;
      try {
        await Promise.race([
          this.call({ type: "ping" }),
          new Promise((_, rej) => {
            timer = setTimeout(() => rej(new Error(tn("ha.pingTimeout"))), PING_TIMEOUT_MS);
          }),
        ]);
      } catch (e) {
        if (this.ws !== ws) return; // bağlantı zaten kapandı, yeniden deneme kuruldu
        lastError.set(e instanceof Error ? e.message : String(e));
        this.fail(ws);
      } finally {
        if (timer) clearTimeout(timer);
      }
    }, PING_EVERY_MS);
    this.startProbe();

    try {
      this.onReady?.();
    } catch (e) {
      console.error("onReady hatası", e);
    }
  }

  // Durum değişince (eski ve yeni durumla) çağrılır; bildirim kuralları buradan beslenir
  onChange:
    | ((
        id: string,
        oldS: Pick<HaEntity, "state" | "attributes"> | null,
        newS: Pick<HaEntity, "state" | "attributes"> | null
      ) => void)
    | null = null;

  private onEvent(ev: any) {
    if (ev?.event_type === "entity_registry_updated") {
      const d = ev.data;
      if (d?.action === "update" && d.old_entity_id && d.old_entity_id !== d.entity_id) {
        this.onRename?.(d.old_entity_id, d.entity_id);
      }
      return;
    }
    if (ev?.event_type !== "state_changed") return;
    const { entity_id, new_state, old_state } = ev.data;
    entities.update((all) => {
      if (new_state) {
        all[entity_id] = { entity_id, state: new_state.state, attributes: new_state.attributes };
      } else {
        delete all[entity_id];
      }
      return all;
    });
    const snap = (x: any) =>
      x ? { state: String(x.state), attributes: (x.attributes ?? {}) as Record<string, any> } : null;
    try {
      this.onChange?.(entity_id, snap(old_state), snap(new_state));
    } catch (e) {
      console.error("onChange hatası", e);
    }
  }
}

export const ha = new HaClient();

// Ağ geri gelince ya da pencere öne gelince geri sayımı beklemeden yeniden dene
if (typeof window !== "undefined") {
  window.addEventListener("online", () => ha.kick());
  window.addEventListener("focus", () => ha.kick());
}

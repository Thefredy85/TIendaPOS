import type { Ctx } from '../main';
import { createSale, listProducts, recentChanges, type PayMethod, type Product, type RemoteChange } from '../api';
import { askConfirm, codeKey, esc, fmtMoney, fmtQty, fmtTime, icon, paintIcons, toast } from '../ui';

// Prueba: vender desde el panel (celular o computadora). El panel no descuenta nada:
// deja una orden "sale_create" y la caja la aplica con sus propias reglas y precios
// (apply_sale_create en src-tauri/src/main.rs). Aquí se ve si quedó o por qué no.

interface Line { p: Product; qty: number }
const PAYS: PayMethod[] = ['Efectivo', 'Tarjeta', 'Transferencia'];

// BarcodeDetector existe en Chrome para Android; en iPhone se busca o se escribe el código.
type Detector = { detect(src: CanvasImageSource): Promise<{ rawValue: string }[]> };
const DetectorCtor = (window as unknown as { BarcodeDetector?: new (o?: unknown) => Detector }).BarcodeDetector;

export async function renderVender(ctx: Ctx, el: HTMLElement) {
  document.getElementById('sub')!.textContent = 'Vender desde aquí (prueba). La caja registra la venta.';
  if (!ctx.canManageDevices) {
    el.innerHTML = '<div class="card empty">Solo el dueño puede vender desde el panel.</div>';
    return;
  }
  el.innerHTML = `<div class="sell">
      <div class="card pad sell-pick">
        <div class="sell-search">
          <input type="search" id="q" placeholder="Nombre o código de barras" autocomplete="off" enterkeyhint="search">
          ${DetectorCtor ? `<button class="btn" id="scan">${icon('scan-barcode')} Escanear</button>` : ''}
        </div>
        <video id="cam" playsinline muted hidden></video>
        <ul class="list" id="results"></ul>
        <div class="sell-cats" id="cats"></div>
        <div class="sell-tiles" id="tiles"></div>
      </div>
      <div class="card pad sell-ticket" id="ticket">
        <h3>${icon('shopping-cart')} Ticket</h3>
        <ul class="list" id="cart"></ul>
        <div class="sell-total"><span>Total</span><b class="num" id="total">${fmtMoney(0)}</b></div>
        <div class="sell-pays" id="pays">${PAYS.map((p, i) => `<button class="btn${i === 0 ? ' primary' : ''}" data-pay="${p}">${p}</button>`).join('')}</div>
        <button class="btn primary sell-go" id="go" disabled>${icon('check')} Cobrar</button>
        <p class="small muted">El precio y la existencia finales los pone la caja. Si no alcanza o la caja está cerrada, la venta no se registra y aquí te dice por qué.</p>
      </div>
      <div id="status"></div>
      <div class="card pad sell-recent">
        <h3>${icon('history')} Ventas de hoy desde el panel</h3>
        <ul class="list" id="recent"><li class="muted small">Cargando…</li></ul>
      </div>
      <button class="sell-bar" id="bar" hidden></button>
    </div>`;
  paintIcons();
  const q = el.querySelector<HTMLInputElement>('#q')!;
  const results = el.querySelector<HTMLElement>('#results')!;
  const cartEl = el.querySelector<HTMLElement>('#cart')!;
  const go = el.querySelector<HTMLButtonElement>('#go')!;
  const status = el.querySelector<HTMLElement>('#status')!;
  const recentEl = el.querySelector<HTMLElement>('#recent')!;
  const catsEl = el.querySelector<HTMLElement>('#cats')!;
  const tilesEl = el.querySelector<HTMLElement>('#tiles')!;
  const bar = el.querySelector<HTMLButtonElement>('#bar')!;
  let category = '';
  let products: Product[] = [];
  let cart: Line[] = [];
  let pay: PayMethod = 'Efectivo';
  let waiting: string | null = null;

  const load = async () => {
    try {
      products = (await listProducts(ctx.business.id)).filter((p) => p.active !== false);
      drawTiles();
    } catch (e) {
      results.innerHTML = `<li class="muted small">No se pudieron cargar los productos: ${esc((e as Error).message)}</li>`;
    }
  };

  // Cuadros como en la caja: categorías arriba y productos de la categoría elegida
  const drawTiles = () => {
    const cats = [...new Set(products.map((p) => p.category || 'Sin categoría'))].sort((a, b) => a.localeCompare(b, 'es'));
    if (category && !cats.includes(category)) category = '';
    catsEl.innerHTML = ['', ...cats].map((c) =>
      `<button class="chip${c === category ? ' on' : ''}" data-cat="${esc(c)}">${c ? esc(c) : 'Todas'}</button>`).join('');
    catsEl.querySelectorAll<HTMLElement>('[data-cat]').forEach((b) => { b.onclick = () => { category = b.dataset.cat ?? ''; drawTiles(); }; });
    const shown = products.filter((p) => !category || (p.category || 'Sin categoría') === category);
    tilesEl.innerHTML = shown.length ? shown.map((p, i) => {
      const inCart = cart.find((l) => l.p.internal_id === p.internal_id)?.qty ?? 0;
      const out = (p.stock ?? 0) <= 0;
      return `<button class="tile${out ? ' out' : ''}${inCart ? ' in' : ''}" data-t="${i}">
        <span class="tname">${esc(p.name ?? p.internal_id)}</span>
        <b class="num">${fmtMoney(p.price)}</b>
        <small class="muted">${out ? 'Sin existencia' : `Hay ${fmtQty(p.stock)}`}</small>
        ${inCart ? `<span class="tqty">${fmtQty(inCart)}</span>` : ''}</button>`;
    }).join('') : '<div class="muted small">No hay productos en esta categoría.</div>';
    tilesEl.querySelectorAll<HTMLElement>('[data-t]').forEach((b) => { b.onclick = () => add(shown[Number(b.dataset.t)]); });
  };

  const total = () => cart.reduce((a, l) => a + (l.p.price ?? 0) * l.qty, 0);
  const drawCart = () => {
    cartEl.innerHTML = cart.length ? cart.map((l, i) => `<li>
        <div class="grow"><div>${esc(l.p.name ?? l.p.internal_id)}</div>
          <div class="small muted">${fmtMoney(l.p.price)} · hay ${fmtQty(l.p.stock)}</div></div>
        <div class="sell-qty"><button class="icon-btn" data-dec="${i}" aria-label="Uno menos">${icon('minus')}</button>
          <b class="num">${fmtQty(l.qty)}</b>
          <button class="icon-btn" data-inc="${i}" aria-label="Uno más">${icon('plus')}</button></div></li>`).join('')
      : '<li class="muted small">El ticket está vacío. Busca o escanea un producto.</li>';
    el.querySelector('#total')!.textContent = fmtMoney(total());
    go.disabled = !cart.length || waiting !== null;
    const count = cart.reduce((a, l) => a + l.qty, 0);
    bar.hidden = !cart.length;
    bar.innerHTML = `${icon('shopping-cart')} ${fmtQty(count)} artículo${count === 1 ? '' : 's'} · <b>${fmtMoney(total())}</b> <span>Ver ticket</span>`;
    drawTiles();
    paintIcons();
    cartEl.querySelectorAll<HTMLElement>('[data-inc]').forEach((b) => { b.onclick = () => add(cart[Number(b.dataset.inc)].p); });
    cartEl.querySelectorAll<HTMLElement>('[data-dec]').forEach((b) => {
      b.onclick = () => { const l = cart[Number(b.dataset.dec)]; l.qty -= 1; if (l.qty <= 0) cart = cart.filter((x) => x !== l); drawCart(); };
    });
  };

  const add = (p: Product) => {
    const line = cart.find((l) => l.p.internal_id === p.internal_id);
    const next = (line?.qty ?? 0) + 1;
    if (next > (p.stock ?? 0)) toast(`Según la nube solo hay ${fmtQty(p.stock)} de ${p.name ?? 'este producto'}`);
    if (line) line.qty = next; else cart.push({ p, qty: 1 });
    drawCart();
  };

  const search = () => {
    const text = q.value.trim().toLowerCase();
    if (!text) { results.innerHTML = ''; return; }
    const code = codeKey(text);
    const exact = code ? products.find((p) => codeKey(p.barcode) === code) : undefined;
    const words = text.split(/\s+/);
    const found = exact ? [exact] : products.filter((p) => words.every((w) => (p.name ?? '').toLowerCase().includes(w))).slice(0, 8);
    results.innerHTML = found.length ? found.map((p, i) => `<li class="click" data-r="${i}">
        <div class="grow"><div>${esc(p.name ?? p.internal_id)}</div><div class="small muted">${esc(p.barcode ?? '')} · hay ${fmtQty(p.stock)}</div></div>
        <b class="num">${fmtMoney(p.price)}</b></li>`).join('') : '<li class="muted small">No se encontró ese producto.</li>';
    results.querySelectorAll<HTMLElement>('[data-r]').forEach((li) => {
      li.onclick = () => { add(found[Number(li.dataset.r)]); q.value = ''; results.innerHTML = ''; q.focus(); };
    });
  };
  q.oninput = search;
  q.onkeydown = (e) => {
    if (e.key !== 'Enter') return;
    const code = codeKey(q.value);
    const p = code ? products.find((x) => codeKey(x.barcode) === code) : undefined;
    if (p) { add(p); q.value = ''; results.innerHTML = ''; }
  };

  el.querySelectorAll<HTMLButtonElement>('[data-pay]').forEach((b) => {
    b.onclick = () => { pay = b.dataset.pay as PayMethod; el.querySelectorAll('[data-pay]').forEach((x) => x.classList.toggle('primary', x === b)); };
  });

  // Cámara: lee códigos hasta encontrar uno que exista, luego se apaga
  const scanBtn = el.querySelector<HTMLButtonElement>('#scan');
  const video = el.querySelector<HTMLVideoElement>('#cam')!;
  let stream: MediaStream | null = null;
  const stopCam = () => { stream?.getTracks().forEach((t) => t.stop()); stream = null; video.hidden = true; };
  if (scanBtn && DetectorCtor) {
    scanBtn.onclick = async () => {
      if (stream) return stopCam();
      try {
        stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: 'environment' } });
      } catch {
        return toast('No se pudo abrir la cámara. Revisa el permiso del navegador.');
      }
      video.srcObject = stream;
      video.hidden = false;
      await video.play();
      const det = new DetectorCtor({ formats: ['ean_13', 'ean_8', 'upc_a', 'upc_e', 'code_128', 'code_39'] });
      const tick = async () => {
        if (!stream || !video.isConnected) return stopCam();
        const codes = await det.detect(video).catch(() => []);
        const p = codes.map((c) => products.find((x) => codeKey(x.barcode) === codeKey(c.rawValue))).find(Boolean);
        if (codes.length && !p) toast(`El código ${codes[0].rawValue} no está en los productos`);
        if (p) { add(p); stopCam(); return; }
        setTimeout(tick, codes.length ? 1500 : 250);
      };
      void tick();
    };
  }

  // Seguimiento: la lista de ventas de hoy sale de la nube, así que sigue ahí aunque
  // salgas de esta pantalla y regreses. Tiempo real + revisión cada 5 s por si el aviso no llega.
  const PILL: Record<RemoteChange['status'], [string, string]> = {
    pendiente: ['wait', 'Esperando a la caja'], aplicado: ['ok', 'Registrada'],
    rechazado: ['bad', 'No registrada'], cancelado: ['off', 'Cancelada'],
  };
  const nameOf = (sku: string) => products.find((p) => p.internal_id === sku)?.name ?? sku;
  const priceOf = (sku: string) => products.find((p) => p.internal_id === sku)?.price ?? 0;
  const drawRecent = (list: RemoteChange[]) => {
    const today = new Date().toDateString();
    const sales = list.filter((c) => c.type === 'sale_create' && new Date(c.created_at).toDateString() === today).slice(0, 15);
    recentEl.innerHTML = sales.length ? sales.map((c) => {
      const items = c.payload.items ?? [];
      const [cls, label] = PILL[c.status] ?? ['off', c.status];
      const sum = items.reduce((a, it) => a + priceOf(it.sku) * it.qty, 0);
      return `<li>
        <div class="grow"><div>${esc(items.map((it) => `${fmtQty(it.qty)} × ${nameOf(it.sku)}`).join(', '))}</div>
          <div class="small muted">${fmtTime(c.created_at)} · ${esc(c.payload.paymentMethod ?? '')} · ${fmtMoney(sum)}</div>
          ${c.status === 'rechazado' && c.result ? `<div class="small bad-text">${esc(c.result)}</div>` : ''}</div>
        <span class="pill ${cls}">${label}</span></li>`;
    }).join('') : '<li class="muted small">Todavía no hay ventas desde el panel hoy.</li>';
  };
  const check = async () => {
    const list = await recentChanges(ctx.business.id, 1).catch(() => null);
    if (!list) return;
    drawRecent(list);
    if (!waiting) return;
    const c = list.find((x) => x.id === waiting);
    if (!c || c.status === 'pendiente') return;
    waiting = null;
    if (c.status === 'aplicado') {
      status.innerHTML = `<div class="banner ok">${icon('check')}<span>La caja registró la venta de ${fmtMoney(total())} (${esc(pay)}).</span></div>`;
      cart = [];
      void load();
    } else {
      status.innerHTML = `<div class="banner bad">${icon('triangle-alert')}<span>La caja no registró la venta: ${esc(c.result ?? c.status)}. El ticket sigue aquí.</span></div>`;
    }
    drawCart();
    paintIcons();
  };
  ctx.onChange((t) => { if (t === 'pos_commands') void check(); });
  ctx.every(5000, () => void check());

  go.onclick = async () => {
    if (!cart.length || waiting) return;
    const ok = await askConfirm(`¿Cobrar ${fmtMoney(total())} en ${pay}?\n${cart.map((l) => `${fmtQty(l.qty)} × ${l.p.name ?? l.p.internal_id}`).join('\n')}`, 'Cobrar');
    if (!ok) return;
    go.disabled = true;
    try {
      waiting = await createSale(ctx.business.id, cart.map((l) => ({ sku: l.p.internal_id, qty: l.qty })), pay);
      status.innerHTML = `<div class="banner wait">${icon('history')}<span>Esperando a la caja… La registra en su siguiente revisión si está encendida y con internet. Puedes salir: abajo verás cómo terminó.</span></div>`;
      paintIcons();
      void check();
    } catch (e) {
      toast((e as Error).message);
      go.disabled = false;
    }
  };

  bar.onclick = () => el.querySelector('#ticket')!.scrollIntoView({ behavior: 'smooth', block: 'start' });

  await load();
  drawCart();
  void check();
  if (window.matchMedia('(min-width: 761px)').matches) q.focus();
}

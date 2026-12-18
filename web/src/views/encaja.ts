import type { Ctx } from '../main';
import { listDevices, listPretickets, type Device, type Preticket } from '../api';
import { ago, esc, fmtMoney, fmtQty, fmtTime, icon, paintIcons } from '../ui';
import { deviceName, deviceState } from './cajas';

// "En caja": el preticket (lo que se está vendiendo antes de cobrar) de cada caja, en vivo.
// Solo lectura: aquí no se cambia nada. La caja manda su ticket cada vez que cambia
// (app de prueba con preticket) y esta pantalla lo consulta cada 2 segundos.

const POLL_MS = 2000;

function ticketCard(d: Device, p: Preticket | undefined): string {
  const st = deviceState(d);
  const online = st.cls === 'ok';
  const head = `<div class="live-head">
      <div><b>${esc(deviceName(d))}</b> <span class="pill ${st.cls}">${st.label}</span></div>
      <div class="small muted">${p?.cashier ? `Cobrando: ${esc(p.cashier)} · ` : ''}${p ? `actualizado ${ago(p.updated_at)}` : ''}</div>
    </div>`;
  if (!p) {
    return `<div class="card pad live-card">${head}
      <p class="small muted">Esta caja todavía no manda su preticket. Aparece cuando tiene la versión de prueba con preticket abierta.</p></div>`;
  }
  const lines = p.items.length
    ? `<div class="ticket live-ticket">${p.items.map((l) => `
        <div class="t-row"><span>${fmtQty(l.qty)} × ${esc(l.name || l.barcode || l.sku || 'Producto')}</span><span class="num">${fmtMoney(l.qty * l.price)}</span></div>
        <div class="t-row small muted"><span>${esc([l.barcode, l.presentation].filter(Boolean).join(' · '))}</span><span>${fmtMoney(l.price)} c/u</span></div>`).join('')}
        <hr><div class="t-row t-big"><span>Total</span><span class="num">${fmtMoney(p.total)}</span></div>
        <div class="t-row small muted"><span>${fmtQty(p.item_count)} pieza(s)</span><span>desde ${fmtTime(p.client_at ?? p.updated_at)}</span></div>
      </div>`
    : `<div class="live-empty">${icon('shopping-cart')}<span>Sin productos en el ticket</span></div>`;
  const held = p.held_count ? `<div class="small muted" style="margin-top:8px">${p.held_count} ticket(s) en espera en la caja</div>` : '';
  const stale = !online && p.items.length
    ? `<div class="banner wait small" style="margin-top:8px">${icon('triangle-alert')}<span>La caja no está conectada: este es el último ticket que mandó.</span></div>` : '';
  return `<div class="card pad live-card${online ? '' : ' live-off'}">${head}${lines}${held}${stale}</div>`;
}

export async function renderEnCaja(ctx: Ctx, el: HTMLElement) {
  document.getElementById('sub')!.textContent = 'Lo que se está vendiendo en la caja, antes de cobrar';
  el.innerHTML = '<div class="card empty">Cargando…</div>';
  let devices: Device[] = [];
  let busy = false;

  const draw = async (withDevices: boolean) => {
    if (busy) return;
    busy = true;
    try {
      if (withDevices || !devices.length) devices = (await listDevices(ctx.business.id)).filter((d) => d.status === 'aprobado');
      const pre = await listPretickets(ctx.business.id);
      if (!devices.length) {
        el.innerHTML = `<div class="card empty">${icon('monitor-smartphone')}<p>Este negocio no tiene cajas aprobadas.</p></div>`;
      } else {
        // primero las cajas que mandan preticket, la más reciente arriba
        const byDev = new Map(pre.map((p) => [p.device_id, p]));
        const sorted = [...devices].sort((a, b) =>
          (byDev.get(b.id)?.updated_at ?? '').localeCompare(byDev.get(a.id)?.updated_at ?? ''));
        el.innerHTML = `<div class="live-grid">${sorted.map((d) => ticketCard(d, byDev.get(d.id))).join('')}</div>
          <p class="small muted" style="margin-top:10px">${icon('eye')} Solo para ver: se actualiza solo cada 2 segundos. Nada de esta pantalla cambia la caja.</p>`;
      }
      paintIcons();
    } catch (e) {
      el.innerHTML = `<div class="card empty">No se pudo cargar: ${esc((e as Error).message)}</div>`;
    } finally {
      busy = false;
    }
  };

  await draw(true);
  ctx.onChange((t) => { if (t === 'pos_devices') void draw(true); });
  ctx.every(POLL_MS, () => { if (!document.hidden) void draw(false); });
  ctx.every(30_000, () => { if (!document.hidden) void draw(true); });
}

import './styles.css';
import { sb } from './supabase';
import { listBusinesses, listDevices, myRole, watchBusiness, type Business, type Role } from './api';
import { esc, icon, paintIcons } from './ui';
import { renderLogin, renderNewPassword, setLoginNotice } from './views/login';
import { idleExpired, startIdleWatch, stopIdleWatch } from './inactividad';
import { renderInicio } from './views/inicio';
import { renderVentas } from './views/ventas';
import { renderCortes } from './views/cortes';
import { renderCajas } from './views/cajas';
import { renderLicencias } from './views/licencias';
import { renderTiendas } from './views/tiendas';
import { renderInventario } from './views/inventario';
import { renderMovimientos } from './views/movimientos';
import { renderReportes } from './views/reportes';
import { renderUsuarios } from './views/usuarios';
import { loadAlerts, renderAlertas } from './views/alertas';
import { renderModificados } from './views/modificados';
import { renderRevision } from './views/revision';
import { renderCatalogos } from './views/catalogos';
import { renderVender } from './views/vender';
import { renderEnCaja } from './views/encaja';

export interface Ctx {
  business: Business;
  role: Role | null;
  // dueño o superadmin: aprueba cajas y da accesos (el gestor solo consulta)
  canManageDevices: boolean;
  // abre el panel de otra tienda, en Inicio o en la sección indicada
  openBusiness(id: string, view?: string): void;
  setAlertCount(n: number): void;
  // las vistas se suscriben para refrescarse cuando cambia algo en la nube
  onChange(fn: (table: string) => void): void;
  // tarea periódica de la vista actual (se detiene al cambiar de sección)
  every(ms: number, fn: () => void): void;
  refreshBadge(): void;
}
export type View = (ctx: Ctx, el: HTMLElement) => Promise<void> | void;

const ROUTES: Record<string, { title: string; icon: string; view: View; superOnly?: boolean; ownerOnly?: boolean }> = {
  // solo el dueño del sistema: todas las tiendas de un vistazo
  tiendas: { title: 'Tiendas', icon: 'layout-grid', view: renderTiendas, superOnly: true },
  inicio: { title: 'Inicio', icon: 'house', view: renderInicio },
  alertas: { title: 'Alertas', icon: 'bell', view: renderAlertas },
  // prueba: vender desde el panel (dueño y superadmin)
  vender: { title: 'Vender', icon: 'shopping-cart', view: renderVender, ownerOnly: true },
  // prueba: ver en vivo el preticket de la caja (solo lectura)
  'en-caja': { title: 'En caja', icon: 'eye', view: renderEnCaja },
  ventas: { title: 'Ventas', icon: 'receipt', view: renderVentas },
  cortes: { title: 'Cortes', icon: 'calculator', view: renderCortes },
  inventario: { title: 'Inventario', icon: 'package', view: renderInventario },
  modificados: { title: 'Modificados', icon: 'history', view: renderModificados },
  revision: { title: 'Revisión', icon: 'stethoscope', view: renderRevision },
  catalogos: { title: 'Catálogos', icon: 'tags', view: renderCatalogos },
  movimientos: { title: 'Movimientos', icon: 'arrow-left-right', view: renderMovimientos },
  reportes: { title: 'Reportes', icon: 'chart-column', view: renderReportes },
  usuarios: { title: 'Usuarios', icon: 'users', view: renderUsuarios },
  cajas: { title: 'Cajas', icon: 'monitor-smartphone', view: renderCajas },
  // solo el dueño del sistema; dueños y gestores ven su licencia en Inicio
  licencias: { title: 'Licencias', icon: 'key-round', view: renderLicencias, superOnly: true },
};
const visible = (key: string) => (!ROUTES[key].superOnly || ctx?.role === 'superadmin')
  && (!ROUTES[key].ownerOnly || ctx?.role === 'superadmin' || ctx?.role === 'owner');
const home = () => (ctx?.role === 'superadmin' ? 'tiendas' : 'inicio');

const app = document.getElementById('app')!;
const BIZ_KEY = 'panel.business';
const SIDE_KEY = 'panel.menu'; // menú de secciones abierto o cerrado, se recuerda en este navegador
let businesses: Business[] = [];
let email = '';
let ctx: Ctx | null = null;
let listeners: ((table: string) => void)[] = [];
let timers: number[] = [];
const clearView = () => { listeners = []; timers.forEach(clearInterval); timers = []; };
let stopWatch: (() => void) | null = null;

function route(): string {
  const r = location.hash.replace(/^#\/?/, '').split('/')[0];
  return ROUTES[r] && visible(r) ? r : home();
}

// Al abrir un enlace de recuperación (enviado desde Supabase) primero se pide la contraseña nueva
let recovering = /type=recovery/.test(location.hash + location.search);
const finishRecovery = () => { recovering = false; history.replaceState(null, '', location.pathname); void boot(); };

async function boot() {
  if (recovering) return renderNewPassword(app, finishRecovery);
  const { data } = await sb.auth.getSession();
  if (!data.session) return renderLogin(app, boot);
  // sesión guardada de hace más de 5 min y medio sin uso: se pide entrar de nuevo
  if (idleExpired()) return endForIdle();
  // cuenta recién creada o contraseña restablecida por el administrador
  if (data.session.user.user_metadata?.must_change_password) {
    return renderNewPassword(app, finishRecovery, 'Tu contraseña es temporal. Elige una nueva para continuar.');
  }
  email = data.session.user.email ?? '';
  startIdleWatch(endForIdle);
  try {
    businesses = await listBusinesses();
  } catch (e) {
    app.innerHTML = `<div class="login-wrap"><div class="card login"><h1>${icon('triangle-alert')} Sin conexión</h1>
      <p>${esc((e as Error).message)}</p><button class="btn primary" id="retry">Reintentar</button></div></div>`;
    paintIcons();
    document.getElementById('retry')!.onclick = boot;
    return;
  }
  if (!businesses.length) {
    app.innerHTML = `<div class="login-wrap"><div class="card login"><h1>${icon('store')} Sin negocios</h1>
      <p>Tu cuenta (<b>${esc(email)}</b>) todavía no tiene acceso a ningún negocio. Pide al administrador o al dueño de la tienda que te dé acceso con este correo.</p>
      <button class="btn" id="out">Cerrar sesión</button></div></div>`;
    paintIcons();
    document.getElementById('out')!.onclick = logout;
    return;
  }
  const saved = localStorage.getItem(BIZ_KEY);
  await selectBusiness(businesses.find((b) => b.id === saved) ?? businesses[0]);
}

async function selectBusiness(business: Business) {
  localStorage.setItem(BIZ_KEY, business.id);
  stopWatch?.();
  clearView();
  const role = await myRole(business.id).catch(() => null);
  ctx = {
    business,
    role,
    canManageDevices: role === 'superadmin' || role === 'owner',
    onChange: (fn) => listeners.push(fn),
    every: (ms, fn) => timers.push(window.setInterval(fn, ms)),
    refreshBadge: () => void refreshBadge(),
    openBusiness: (id, view = 'inicio') => {
      const b = businesses.find((x) => x.id === id);
      if (!b) return;
      history.pushState(null, '', `#/${view}`); // sin disparar hashchange: selectBusiness ya dibuja
      void selectBusiness(b);
    },
    setAlertCount: (n) => { alertCount = n; paintAlertBadge(); },
  };
  // Una venta llega como varios avisos (la venta y un movimiento por renglón) y la carga
  // inicial de una caja como cientos: se juntan por tabla y la vista se refresca una vez.
  const pending = new Map<string, number>();
  stopWatch = watchBusiness(business.id, (table) => {
    if (pending.has(table)) return;
    pending.set(table, window.setTimeout(() => {
      pending.delete(table);
      listeners.forEach((fn) => fn(table));
      if (table === 'pos_devices') void refreshBadge();
    }, 1200));
  });
  render();
  void refreshAlerts();
}

// Si dos negocios se llaman igual (p. ej. el nombre de fabrica del POS), se agrega la licencia
function bizLabel(b: Business): string {
  const name = b.name || b.license_key;
  const twins = businesses.filter((x) => (x.name || x.license_key) === name).length > 1;
  return twins ? `${name} · ${b.license_key}` : name;
}

function shell(current: string): string {
  const nav = Object.entries(ROUTES).filter(([key]) => visible(key)).map(([key, r]) =>
    `<a class="nav${key === current ? ' on' : ''}" href="#/${key}">${icon(r.icon)}<span>${r.title}</span>${key === 'cajas' ? '<span class="count" id="badge" hidden></span>' : ''}${key === 'alertas' ? '<span class="count" id="badge-alerts" hidden></span>' : ''}</a>`,
  ).join('');
  const options = businesses.map((b) =>
    `<option value="${b.id}"${b.id === ctx!.business.id ? ' selected' : ''}>${esc(bizLabel(b))}</option>`).join('');
  // el superadmin ve las alertas de todas las tiendas: ahí el selector de tienda no aplica
  const allStores = current === 'tiendas' || (current === 'alertas' && ctx!.role === 'superadmin');
  const heading = current === 'tiendas' ? 'Todas las tiendas' : allStores ? 'Alertas de todas las tiendas' : esc(bizLabel(ctx!.business));
  const closed = localStorage.getItem(SIDE_KEY) === 'cerrado';
  return `<div class="layout${closed ? ' side-closed' : ''}">
    <nav class="side" aria-label="Secciones">
      <div class="brand">${icon('store')} Tienda POS</div>
      ${nav}
      <div class="side-foot">${esc(email)}<br><button id="logout">${icon('log-out')} Salir</button></div>
    </nav>
    <main class="main">
      <div class="top">
        <div class="top-title"><button class="icon-btn side-toggle" id="side-toggle" aria-label="${closed ? 'Mostrar menú' : 'Ocultar menú'}" title="${closed ? 'Mostrar menú' : 'Ocultar menú'}">${icon(closed ? 'panel-left-open' : 'panel-left-close')}</button>
          <div><h1>${heading}</h1><div class="sub" id="sub"></div></div></div>
        <div style="display:flex;gap:8px;align-items:center;flex-wrap:wrap">
          ${businesses.length > 1 && !allStores ? `<select class="biz-select" id="biz" aria-label="Negocio">${options}</select>` : ''}
          <button class="btn top-logout" id="logout-top" title="${esc(email)}">${icon('log-out')} Salir</button>
        </div>
      </div>
      <div id="view"></div>
    </main>
  </div>`;
}

function render() {
  if (!ctx) return;
  clearView();
  const current = route();
  app.innerHTML = shell(current);
  paintIcons();
  document.getElementById('logout')!.onclick = logout;
  document.getElementById('logout-top')!.onclick = logout;
  document.getElementById('side-toggle')!.onclick = () => {
    const layout = app.querySelector('.layout')!;
    const nowClosed = layout.classList.toggle('side-closed');
    localStorage.setItem(SIDE_KEY, nowClosed ? 'cerrado' : 'abierto');
    const btn = document.getElementById('side-toggle')!;
    const label = nowClosed ? 'Mostrar menú' : 'Ocultar menú';
    btn.setAttribute('aria-label', label); btn.title = label;
    btn.innerHTML = icon(nowClosed ? 'panel-left-open' : 'panel-left-close');
    paintIcons();
  };
  const biz = document.getElementById('biz') as HTMLSelectElement | null;
  if (biz) biz.onchange = () => selectBusiness(businesses.find((b) => b.id === biz.value)!);
  void refreshBadge();
  paintAlertBadge();
  void ROUTES[current].view(ctx, document.getElementById('view')!);
}

// Globo de Alertas: se calcula al entrar a una tienda y cada 5 minutos (descarga productos)
let alertCount = 0;
function paintAlertBadge() {
  const b = document.getElementById('badge-alerts');
  if (b) { b.textContent = String(alertCount); b.hidden = alertCount === 0; }
}
async function refreshAlerts() {
  const current = ctx;
  if (!current) return;
  const n = await loadAlerts(current).then((a) => a.length).catch(() => null);
  if (n !== null && ctx === current) { alertCount = n; paintAlertBadge(); }
}
window.setInterval(() => void refreshAlerts(), 5 * 60_000);

// Globo con el número de cajas esperando aprobación
async function refreshBadge() {
  if (!ctx) return;
  const pending = (await listDevices(ctx.business.id).catch(() => [])).filter((d) => d.status === 'pendiente').length;
  const b = document.getElementById('badge');
  if (b) { b.textContent = String(pending); b.hidden = pending === 0; }
}

// Cierre por inactividad: solo en este navegador (las demás sesiones del usuario siguen)
async function endForIdle() {
  stopIdleWatch();
  stopWatch?.();
  clearView();
  ctx = null;
  setLoginNotice('Tu sesión se cerró por inactividad. Vuelve a entrar.');
  history.replaceState(null, '', location.pathname);
  await sb.auth.signOut({ scope: 'local' });
  // normalmente ya la dibujó el aviso SIGNED_OUT (con el mensaje); por si no llegó
  if (!app.querySelector('.login')) renderLogin(app, boot);
}

async function logout() {
  stopIdleWatch();
  stopWatch?.();
  clearView();
  await sb.auth.signOut();
  ctx = null;
  location.hash = '';
  void boot();
}

window.addEventListener('hashchange', () => { if (!recovering) render(); });
sb.auth.onAuthStateChange((event) => {
  if (event === 'SIGNED_OUT') { stopIdleWatch(); stopWatch?.(); clearView(); ctx = null; renderLogin(app, boot); }
  // llegó desde un enlace de recuperación
  if (event === 'PASSWORD_RECOVERY') { recovering = true; stopIdleWatch(); stopWatch?.(); clearView(); ctx = null; renderNewPassword(app, finishRecovery); }
});

if ('serviceWorker' in navigator && import.meta.env.PROD) {
  navigator.serviceWorker.register('/sw.js').catch(() => {});
}

void boot();

// Prueba de pantalla de Tienda POS.
//
// Abre el src/index.html REAL en Chromium, conectado a la logica REAL del programa
// (la que compila src-tauri, servida por `cargo test ui_bridge`). Toca productos,
// escanea, cobra y revisa que el inventario baje. Se ejecuta antes de publicar cada
// version; si algo falla, la version NO se publica.
//
// Uso:  node tests/ui-smoke.mjs
// Opcionales: PW_CHANNEL=chrome (usar Chrome instalado), PW_CHROME=/ruta/chromium,
//             CARGO_OFFLINE=1, TEST_BRIDGE_PORT=8765

import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { fileURLToPath, pathToFileURL } from 'node:url';
import path from 'node:path';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
let playwright;
try { playwright = require('playwright'); } catch { playwright = require('playwright-core'); }
const { chromium } = playwright;

// La raiz del proyecto es la carpeta que contiene src-tauri (funciona aunque este archivo
// quede en la raiz o dentro de la carpeta tests).
let root = path.dirname(fileURLToPath(import.meta.url));
for (let i = 0; i < 4 && !existsSync(path.join(root, 'src-tauri')); i++) root = path.resolve(root, '..');
const indexUrl = pathToFileURL(path.join(root, 'src', 'index.html')).href;
const PORT = process.env.TEST_BRIDGE_PORT || '8765';
const BRIDGE = `http://127.0.0.1:${PORT}/call`;

let failures = 0;
const ok = (name) => console.log(`  OK    ${name}`);
const bad = (name, extra = '') => { failures++; console.log(`  FALLA ${name} ${extra}`); };
const check = (cond, name, extra = '') => (cond ? ok(name) : bad(name, extra));

async function call(op, payload = {}, token = '') {
  const r = await fetch(BRIDGE, { method: 'POST', body: JSON.stringify({ op, payload, sessionToken: token }) });
  return r.json();
}

async function waitForBridge() {
  for (let i = 0; i < 600; i++) {
    try { await call('bootstrap'); return; } catch { await new Promise((r) => setTimeout(r, 500)); }
  }
  throw new Error('No arranco el servidor de pruebas (cargo test ui_bridge)');
}

const product = (sku, barcode, name, price, stock) => ({
  sku, barcode, name, category: 'Bebidas', presentation: 'Pieza', unit: 'pieza',
  stock, minStock: 1, price, cost: price / 2, active: true,
});

async function seed(extra = []) {
  await call('__test_reset');
  const list = [
    product('BEB-0001', '111', 'Agua', 12.5, 10),
    product('P1759000000000ABC', '222', 'Refresco', 18, 5),
    product('GRA-0001', '', 'Granel', 9, 7), // producto viejo SIN codigo de barras
    ...extra,
  ];
  for (const p of list) await call('__test_put_product', p);
}

async function newPage(browser) {
  const context = await browser.newContext({ viewport: { width: 1400, height: 900 } });
  await context.route((url) => !url.toString().startsWith('file:'), (route) => route.abort());
  const page = await context.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  await page.exposeFunction('__bridge', (op, payload, token) => call(op, payload, token));
  await page.addInitScript(() => {
    window.__TAURI__ = {
      tauri: {
        invoke: async (cmd, args) => {
          if (cmd === 'backend_call') return await window.__bridge(args.op, args.payload || {}, args.sessionToken || '');
          if (cmd === 'check_license') return await window.__bridge('license_status', {}, '');
          if (cmd === 'check_for_update') return { available: false };
          // preticket para el panel: se guarda cada copia que manda la pantalla
          if (cmd === 'preticket_set') { (window.__pre = window.__pre || []).push(JSON.parse(JSON.stringify(args.ticket))); return { ok: true }; }
          return { ok: true };
        },
      },
    };
  });
  await page.goto(indexUrl);
  return { page, errors, context };
}

const toastHas = (page, text, timeout = 6000) =>
  page.waitForFunction((t) => (document.getElementById('toast')?.textContent || '').includes(t), text, { timeout });

async function login(page) {
  await page.fill('#authCode', '1234');
  await page.press('#authCode', 'Enter');
  await page.waitForFunction(() => !document.body.classList.contains('locked'), null, { timeout: 8000 });
  // v0.2.24: al entrar se ve Inicio; los casos de venta siguen en la pantalla de Venta (como F1)
  await page.evaluate(() => { if (state.view === 'home') show('pos'); });
}

async function openCash(page) {
  await page.waitForSelector('#openCashDialog[open]', { timeout: 8000 });
  await page.fill('#openCashAmountInput', '100');
  await page.click('#openCashForm button');
  await page.waitForFunction(() => !document.getElementById('openCashDialog').open, null, { timeout: 8000 });
}

async function tapProduct(page, sku) {
  // v0.2.23: los productos se ven en la misma pantalla de venta (ya no hay ventana aparte)
  await page.click('[data-cat="Bebidas"]');
  await page.click(`#productGrid [data-add="${sku}"]`);
}

const cartRows = (page) => page.locator('#cartList .cart-row').count();
const stock = async (sku) => (await call('__test_get_product', { sku })).stock;

async function pay(page) {
  await page.click('#checkoutBtn');
  // v0.2.24: cobro en un paso; Cobrar con "Recibido" vacío = efectivo exacto
  await page.waitForSelector('#confirmPayBtn', { state: 'visible' });
  await page.click('#confirmPayBtn');
}

async function main() {
  const cargoArgs = ['test', ...(process.env.CARGO_OFFLINE ? ['--offline'] : []), 'ui_bridge', '--', '--ignored', '--nocapture'];
  const server = spawn('cargo', cargoArgs, {
    cwd: path.join(root, 'src-tauri'),
    env: { ...process.env, TEST_BRIDGE_PORT: PORT },
    stdio: 'ignore',
    shell: process.platform === 'win32',
  });
  const launch = { headless: true };
  if (process.env.PW_CHANNEL) launch.channel = process.env.PW_CHANNEL;
  if (process.env.PW_CHROME) launch.executablePath = process.env.PW_CHROME;
  let browser;
  try {
    await waitForBridge();
    browser = await chromium.launch(launch);

    console.log('\n1) Vender tocando productos, escaneando y cobrando');
    await seed();
    let { page, errors, context } = await newPage(browser);
    await login(page);
    await openCash(page);
    await tapProduct(page, 'BEB-0001');
    check((await cartRows(page)) === 1, 'tocar un producto lo agrega al ticket');
    await page.fill('#scanInput', '222');
    await page.press('#scanInput', 'Enter');
    await page.waitForTimeout(300);
    check((await cartRows(page)) === 2, 'escanear un codigo de barras agrega el producto');
    await tapProduct(page, 'GRA-0001');
    check((await cartRows(page)) === 3, 'un producto viejo SIN codigo de barras tambien se puede tocar');
    await page.click('#cartList [data-inc="BEB-0001"]');
    await page.waitForTimeout(300);
    const qtyText = await page.locator('#cartList .cart-row').first().innerText();
    check(/2/.test(qtyText), 'el boton + del ticket suma una pieza');
    await pay(page);
    try {
      await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 });
      ok('el cobro se completa y sale el ticket');
    } catch { bad('el cobro se completa y sale el ticket'); }
    check((await stock('BEB-0001')) === 8, 'inventario: Agua 10 -> 8', `(quedo ${await stock('BEB-0001')})`);
    check((await stock('P1759000000000ABC')) === 4, 'inventario: Refresco 5 -> 4');
    check((await stock('GRA-0001')) === 6, 'inventario: Granel 7 -> 6');
    check(errors.length === 0, 'sin errores de JavaScript en pantalla', errors.join(' | '));
    await context.close();

    console.log('\n2) Un precio cambia mientras el ticket esta abierto');
    await seed();
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    await openCash(page);
    await tapProduct(page, 'BEB-0001');
    const admin = await call('login', { code: '1234' });
    await call('save_product', { editingSku: 'BEB-0001', record: { ...product('BEB-0001', '111', 'Agua', 13.5, 10) } }, admin.sessionToken);
    await page.evaluate(() => loadData()); // la pantalla se actualiza (como al sincronizar)
    try { await toastHas(page, 'Se actualizaron precios'); ok('avisa que cambio el precio del producto en el ticket'); } catch { bad('avisa que cambio el precio del producto en el ticket'); }
    const total = await page.locator('#cartList').innerText();
    check(total.includes('13.50'), 'el ticket ya muestra el precio nuevo', total.replace(/\s+/g, ' '));
    await pay(page);
    try { await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }); ok('el cobro con el precio nuevo funciona'); } catch { bad('el cobro con el precio nuevo funciona'); }
    check((await stock('BEB-0001')) === 9, 'inventario: Agua 10 -> 9');
    await context.close();

    console.log('\n3) El servidor rechaza un total que no coincide (recuperacion)');
    await seed();
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    await openCash(page);
    await tapProduct(page, 'BEB-0001');
    const admin2 = await call('login', { code: '1234' });
    await call('save_product', { editingSku: 'BEB-0001', record: { ...product('BEB-0001', '111', 'Agua', 14.5, 10) } }, admin2.sessionToken);
    // simula que la pantalla no se dio cuenta del cambio (solo la primera vez)
    await page.evaluate(() => { const orig = window.syncCartPrices; let first = true; window.syncCartPrices = function () { if (first) { first = false; return []; } return orig(); }; });
    await pay(page);
    try { await toastHas(page, 'El total cambió'); ok('se recupera y avisa en lugar de dejar la caja trabada'); } catch { bad('se recupera y avisa en lugar de dejar la caja trabada'); }
    check((await stock('BEB-0001')) === 10, 'no se descuento inventario en el intento fallido');
    await page.click('#confirmPayBtn');
    try { await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }); ok('despues de recuperarse se puede cobrar'); } catch { bad('despues de recuperarse se puede cobrar'); }
    check((await stock('BEB-0001')) === 9, 'inventario: Agua 10 -> 9');
    await context.close();

    console.log('\n4) Alerta de codigos de barras duplicados al iniciar sesion');
    await seed([product('DUP-0001', '999', 'Galleta A', 10, 3), product('DUP-0002', '999', 'Galleta B', 11, 4)]);
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    try { await page.waitForSelector('#duplicateCodesDialog[open]', { timeout: 6000 }); ok('sale la ventana de duplicados'); } catch { bad('sale la ventana de duplicados'); }
    const dupText = await page.locator('#duplicateCodesList').innerText().catch(() => '');
    check(dupText.includes('Galleta A') && dupText.includes('Galleta B'), 'lista los dos productos repetidos', dupText);
    await page.click('[data-edit-dup="DUP-0002"]');
    try {
      await page.waitForFunction(() => document.getElementById('nameInput')?.value === 'Galleta B', null, { timeout: 5000 });
      ok('el boton Editar abre el producto correcto');
    } catch { bad('el boton Editar abre el producto correcto'); }
    check((await page.locator('#productForm label', { hasText: /^SKU/ }).count()) === 0, 'el formulario de producto ya no pide SKU');
    check((await stock('DUP-0002')) === 4 && (await stock('DUP-0001')) === 3, 'abrir la alerta no cambia inventarios');
    await context.close();

    // Falla real reportada en tiendas (v0.2.9 a v0.2.11): "agrego productos y no aparecen".
    // Pulsar Editar y salir sin guardar hacia que el siguiente producto "nuevo" pisara al editado.
    console.log('\n5) Dar de alta productos desde el formulario (sin tocar ventas ni inventario)');
    await seed([product('DUP-0001', '999', 'Galleta A', 10, 3), product('DUP-0002', '999', 'Galleta B', 11, 4)]);
    const boss = await call('login', { code: '1234' });
    for (const name of ['Bebidas', 'Botanas', 'Abarrotes']) await call('save_catalog', { kind: 'category', name }, boss.sessionToken);
    await call('open_cash_register', { openingAmount: 100 }, boss.sessionToken);
    await call('checkout', { clientId: 'S-ANTES', items: [{ sku: 'BEB-0001', qty: 2 }], payments: { Efectivo: 25 } }, boss.sessionToken);
    const snapshot = async () => {
      const d = await call('data', {}, (await call('login', { code: '1234' })).sessionToken);
      return { products: d.products || [], sales: JSON.stringify((d.sales || []).map((s) => [s.id, s.total, s.itemsJson])) };
    };
    const before = await snapshot();
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    if (await page.locator('#duplicateCodesDialog[open]').count()) await page.click('#closeDuplicateCodesBtn').catch(() => {});
    const fillProduct = async ({ barcode, name, category, price, cost, stock: qty }) => {
      // v0.2.24: el formulario solo aparece al pulsar "Nuevo producto" o "Editar"
      if (!(await page.locator('#productForm').isVisible())) await page.click('#productNewBtn');
      await page.fill('#barcodeInput', barcode);
      await page.fill('#nameInput', name);
      await page.selectOption('#categoryInput', category);
      await page.fill('#costInput', String(cost));
      await page.fill('#priceInput', String(price));
      if (qty !== undefined && !(await page.locator('#stockInput').isDisabled())) await page.fill('#stockInput', String(qty));
      await page.evaluate(() => document.getElementById('productForm').requestSubmit());
      // espera a que termine el guardado (el formulario se limpia) o a que pida confirmar
      await page.waitForFunction(() => document.getElementById('barcodeInput').value === '' || document.getElementById('confirmDialog').open, null, { timeout: 6000 }).catch(() => {});
      await page.waitForTimeout(400);
    };
    const findByBarcode = async (bc) => {
      // espera hasta 4 s a que el alta llegue a la base (la pantalla guarda de forma asíncrona)
      for (let i = 0; i < 20; i++) { const p = (await snapshot()).products.find((x) => x.barcode === bc); if (p) return p; await page.waitForTimeout(200); }
      return undefined;
    };
    const inProductsTable = (name) => page.locator('#productsTable', { hasText: name }).count();
    const inSaleGrid = async (p) => {
      await page.evaluate(() => show('pos'));
      await page.waitForTimeout(300);
      if (!(await page.locator(`[data-cat="${p.category}"]`).count())) return false;
      await page.click(`[data-cat="${p.category}"]`);
      await page.waitForTimeout(300);
      const n = await page.locator(`#productGrid [data-add="${p.sku}"]`).count();
      return n > 0;
    };

    // a) alta normal
    await page.evaluate(() => show('products'));
    // v0.2.24: tabla a todo el ancho; el formulario aparece solo con Nuevo o Editar y dice cuál es
    check(!(await page.locator('#productForm').isVisible()), 'v0.2.24) al entrar a Productos el formulario está oculto');
    await page.click('#productNewBtn');
    check((await page.locator('#productFormTitle').innerText()) === 'Nuevo producto' && !(await page.locator('#stockInput').isDisabled()), 'v0.2.24) "Nuevo producto" abre el formulario de alta con existencia inicial');
    await page.click('#closeProductFormBtn');
    check(!(await page.locator('#productForm').isVisible()), 'v0.2.24) la ✕ cierra el formulario');
    await fillProduct({ barcode: '7501000000017', name: 'Galletas Nuevas', category: 'Botanas', price: 20, cost: 12, stock: 6 });
    let created = await findByBarcode('7501000000017');
    check(!!created && created.stock === 6, 'a) un alta normal se guarda con su existencia');
    check((await inProductsTable('Galletas Nuevas')) > 0, 'a) aparece en la tabla de Productos');
    check(created && (await inSaleGrid(created)), 'a) aparece en Venta dentro de su categoria');
    // v0.2.24: al guardar, el cursor ya no brinca al código si se está escribiendo en otro campo
    // (antes el texto del nombre podía caer en el código de barras y el alta no se guardaba)
    await page.evaluate(() => show('products'));
    if (!(await page.locator('#productForm').isVisible())) await page.click('#productNewBtn');
    await page.fill('#barcodeInput', '7501000000079');
    await page.fill('#nameInput', 'Prueba Cursor');
    await page.selectOption('#categoryInput', 'Botanas');
    await page.fill('#priceInput', '9');
    await page.fill('#stockInput', '1');
    await page.evaluate(() => document.getElementById('productForm').requestSubmit());
    await page.waitForFunction(() => document.getElementById('barcodeInput').value === '', null, { timeout: 6000 }).catch(() => {});
    await page.focus('#nameInput');
    await page.waitForTimeout(600);
    check(await page.evaluate(() => document.activeElement?.id === 'nameInput'), 'v0.2.24) después de guardar, el cursor se queda donde se está escribiendo');
    await page.evaluate(() => { $('productForm').reset(); });

    // b) categoria que aun no tenia productos
    await page.evaluate(() => show('products'));
    await fillProduct({ barcode: '7501000000024', name: 'Frijol Nuevo', category: 'Abarrotes', price: 30, cost: 20, stock: 4 });
    created = await findByBarcode('7501000000024');
    check(!!created && created.category === 'Abarrotes', 'b) se guarda en una categoria sin productos');
    check(created && (await inSaleGrid(created)), 'b) aparece en Venta dentro de la categoria nueva');

    // c) con texto en el buscador de Productos
    await page.evaluate(() => show('products'));
    await page.fill('#productSearchInput', 'galleta a');
    await page.dispatchEvent('#productSearchInput', 'input');
    await fillProduct({ barcode: '7501000000031', name: 'Jugo Nuevo', category: 'Bebidas', price: 15, cost: 9, stock: 3 });
    check(!!(await findByBarcode('7501000000031')), 'c) se guarda aunque el buscador tenga texto');
    check((await inProductsTable('Jugo Nuevo')) > 0, 'c) aparece en la tabla (el buscador se limpia)');

    // d) LA FALLA: Editar desde la alerta de duplicados, salir sin guardar y dar de alta otro
    await page.evaluate(() => editProduct('DUP-0002'));
    check(await page.locator('#editingBanner:not(.hide)').count() > 0, 'd) al editar se ve el aviso "Editando"');
    check((await page.locator('#productFormTitle').innerText()) === 'Editar producto' && (await page.locator('#stockInput').isDisabled()), 'v0.2.24) Editar dice "Editar producto" y no deja cambiar la existencia');
    await page.evaluate(() => show('pos'));
    await page.waitForTimeout(300);
    await page.evaluate(() => show('products'));
    check(await page.evaluate(() => document.getElementById('editingSku').value === ''), 'd) salir de Productos sin guardar cancela la edicion');
    await fillProduct({ barcode: '7501000000048', name: 'Chocolate Nuevo', category: 'Botanas', price: 14, cost: 8, stock: 5 });
    created = await findByBarcode('7501000000048');
    check(!!created && created.sku !== 'DUP-0002', 'd) se crea un producto NUEVO');
    const galletaB = (await snapshot()).products.find((p) => p.sku === 'DUP-0002');
    check(galletaB && galletaB.name === 'Galleta B' && galletaB.barcode === '999' && galletaB.stock === 4, 'd) "Galleta B" queda intacta', JSON.stringify(galletaB));

    // e) Editar y luego Cancelar edicion
    await page.evaluate(() => editProduct('DUP-0001'));
    await page.click('#cancelEditBtn');
    await fillProduct({ barcode: '7501000000055', name: 'Cafe Nuevo', category: 'Abarrotes', price: 40, cost: 25, stock: 2 });
    check(!!(await findByBarcode('7501000000055')), 'e) despues de Cancelar edicion, el alta crea un producto nuevo');

    // f) una edicion que cambia nombre Y codigo pide confirmar; si se cancela no cambia nada
    await page.evaluate(() => editProduct('DUP-0001'));
    await fillProduct({ barcode: '7501000000062', name: 'Otra Cosa', category: 'Bebidas', price: 10, cost: 5 });
    check(await page.locator('#confirmDialog[open]').count() > 0, 'f) cambiar nombre y codigo a la vez pide confirmacion');
    await page.click('#cancelConfirmBtn').catch(() => {});
    await page.waitForTimeout(500);
    const galletaA = (await snapshot()).products.find((p) => p.sku === 'DUP-0001');
    check(galletaA && galletaA.name === 'Galleta A' && galletaA.barcode === '999', 'f) al cancelar, el producto no cambia');

    // g) nada de lo anterior toco ventas ni existencias de lo que ya habia
    const after = await snapshot();
    check(after.sales === before.sales, 'g) las ventas quedan intactas');
    check(before.products.every((b) => after.products.some((a) => a.sku === b.sku && a.stock === b.stock && a.name === b.name && a.barcode === b.barcode)),
      'g) los productos que ya existian (nombre, codigo y existencia) quedan intactos');
    check(after.products.length === before.products.length + 6, 'g) se crearon exactamente 6 productos nuevos', `${before.products.length} -> ${after.products.length}`);
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // La ventana de impresion se reemplaza por una falsa para no esperar a una impresora.
    const fakePrint = () => {
      const w = { document: { open() {}, write() {}, close() {} }, focus() {}, print() {}, close() {} };
      window.open = () => w;
    };
    const dataNow = async () => call('data', {}, (await call('login', { code: '1234' })).sessionToken);
    const sellByScan = async (code) => {
      await page.fill('#scanInput', code);
      await page.press('#scanInput', 'Enter');
      await page.waitForTimeout(300);
      await pay(page);
      await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
      await page.waitForTimeout(300);
    };

    console.log('\n6) Caja, Corte X, cancelar una venta y Corte Z desde la pantalla');
    await seed();
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await login(page);
    await openCash(page);
    await sellByScan('111');   // Agua 12.5
    await sellByScan('222');   // Refresco 18
    let d = await dataNow();
    check((d.sales || []).length === 2, '6) se registran las dos ventas', `ventas: ${(d.sales || []).length}`);

    await page.evaluate(() => show('cashcut'));
    await page.click('#cashCutXBtn');
    await page.waitForTimeout(1200);
    d = await dataNow();
    const xs = (d.cashCuts || []).filter((c) => c.type === 'x');
    check(xs.length === 1 && xs[0].total === 30.5 && xs[0].salesCount === 2, '6) el Corte X suma las ventas del turno', JSON.stringify(xs.map((c) => [c.total, c.salesCount])));
    check(d.cashState && d.cashState.isOpen === true, '6) el Corte X no cierra la caja');

    const refrescoSale = (d.sales || []).find((s) => String(s.itemsJson || '').includes('P1759000000000ABC'));
    await page.evaluate(() => show('sales'));
    await page.waitForTimeout(400);
    await page.click(`[data-cancel-sale="${refrescoSale.id}"]`);
    await page.waitForSelector('#confirmDialog[open]', { timeout: 4000 }).catch(() => {});
    await page.click('#acceptConfirmBtn');
    await page.waitForTimeout(1200);
    check((await stock('P1759000000000ABC')) === 5, '6) cancelar la venta devuelve el Refresco al inventario (4 -> 5)');
    check((await page.locator(`[data-cancel-sale="${refrescoSale.id}"]`).count()) === 0, '6) una venta cancelada ya no se puede cancelar otra vez');
    check((await stock('P1759000000000ABC')) === 5, '6) el inventario se devuelve una sola vez');

    // con un producto en el ticket, el Corte Z no se permite
    await page.evaluate(() => show('pos'));
    await tapProduct(page, 'BEB-0001');
    await page.evaluate(() => show('cashcut'));
    await page.click('#cashCutZBtn');
    await page.waitForTimeout(500);
    check((await page.locator('#confirmZDialog[open]').count()) === 0, '6) el Corte Z se niega con un ticket sin cobrar');
    try { await toastHas(page, 'No se puede cerrar el turno'); ok('6) avisa por que no se puede hacer el Corte Z'); } catch { bad('6) avisa por que no se puede hacer el Corte Z'); }
    await page.evaluate(() => { state.cart = []; saveCartDraft(); renderCart(); });   // se vacia el ticket

    await page.click('#cashCutZBtn');
    await page.waitForSelector('#confirmZDialog[open]', { timeout: 4000 }).catch(() => {});
    await page.click('#confirmZBtn');
    await page.waitForTimeout(1500);
    d = await dataNow();
    const zs = (d.cashCuts || []).filter((c) => c.type === 'z');
    check(zs.length === 1 && zs[0].total === 12.5 && zs[0].salesCount === 1, '6) el Corte Z no cuenta la venta cancelada', JSON.stringify(zs.map((c) => [c.total, c.salesCount])));
    check(d.cashState && d.cashState.isOpen === false, '6) el Corte Z cierra la caja');
    check((await stock('BEB-0001')) === 9 && (await stock('GRA-0001')) === 7, '6) el inventario solo cambio por lo vendido');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    console.log('\n7) Un cajero abre caja, cobra y hace su corte desde la pantalla');
    await seed();
    const boss7 = await call('login', { code: '1234' });
    await call('save_user', { username: '2001', password: '2001', displayName: 'Ana', role: 'cajero' }, boss7.sessionToken);
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await page.fill('#authCode', '2001');
    await page.press('#authCode', 'Enter');
    await page.waitForFunction(() => !document.body.classList.contains('locked'), null, { timeout: 8000 });
    await page.evaluate(() => { if (state.view === 'home') show('pos'); }); // v0.2.24: al entrar se ve Inicio
    check(await page.evaluate(() => state.user && state.user.role === 'cajero'), '7) el cajero entra con su clave');
    await openCash(page);
    await sellByScan('111');
    check((await stock('BEB-0001')) === 9, '7) el cajero cobra y descuenta inventario');
    await page.evaluate(() => show('cashcut'));
    await page.click('#cashCutXBtn');
    await page.waitForTimeout(1200);
    d = await dataNow();
    check((d.cashCuts || []).some((c) => c.type === 'x' && c.total === 12.5), '7) el cajero hace su Corte X');
    check(await page.evaluate(() => !canManage()), '7) el cajero no puede administrar productos');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // Falla reportada: "a veces no se descuentan los productos" y "toma mal los códigos".
    console.log('\n8) Método de descuento: ceros a la izquierda, códigos repetidos y productos sin existencia');
    // NEG-001 viene de una versión vieja (ya estaba en negativo): el diagnóstico lo sigue mostrando
    await seed([product('DUP-0001', '0750100', 'Galleta A', 10, 3), product('DUP-0002', '750100', 'Galleta B', 11, 4), product('CERO-001', '555', 'Chicle', 5, 0), product('NEG-001', '556', 'Mazapán', 4, -2)]);
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await login(page);
    try { await page.waitForSelector('#duplicateCodesDialog[open]', { timeout: 4000 }); ok('8) al entrar avisa que 0750100 y 750100 son el mismo código'); } catch { bad('8) al entrar avisa que 0750100 y 750100 son el mismo código'); }
    await page.click('#closeDuplicateCodesBtn').catch(() => {});
    await openCash(page);
    const scan = async (code) => { await page.fill('#scanInput', code); await page.press('#scanInput', 'Enter'); await page.waitForTimeout(300); };
    await scan('0111');
    check(await page.evaluate(() => state.cart.some((l) => l.sku === 'BEB-0001')), '8) un código con un cero de más se reconoce (0111 = 111)');
    await scan('750100');
    check((await page.locator('#dupScanDialog[open]').count()) > 0, '8) un código repetido abre la ventana "¿cuál producto es?"');
    check((await page.locator('#dupScanList [data-dup-fix]').count()) === 2, '8) la ventana ofrece Corregir para cada producto');
    await page.click('[data-dup-sell="DUP-0002"]');
    await page.waitForTimeout(300);
    check(await page.evaluate(() => state.cart.some((l) => l.sku === 'DUP-0002') && !state.cart.some((l) => l.sku === 'DUP-0001')), '8) se vende el producto elegido, no el primero de la lista');
    // v0.2.18: lo que no hay NO se vende (antes se vendía y quedaba en negativo)
    await scan('555');
    check((await page.locator('#noStockDialog[open]').count()) > 0, '8) un producto sin existencia abre la ventana "Sin existencia"');
    check(await page.evaluate(() => !state.cart.some((l) => l.sku === 'CERO-001')), '8) un producto sin existencia NO entra al ticket');
    await page.click('#cancelNoStockBtn');
    await scan('556');
    check(await page.evaluate(() => !state.cart.some((l) => l.sku === 'NEG-001')), '8) un producto en negativo tampoco se vende');
    await page.click('#cancelNoStockBtn').catch(() => {});
    await pay(page);
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    await page.waitForTimeout(800);
    const s8 = [await stock('BEB-0001'), await stock('DUP-0002'), await stock('CERO-001')];
    check(JSON.stringify(s8) === JSON.stringify([9, 3, 0]), '8) cada producto se descuenta exacto en la base (Agua 9, Galleta B 3, Chicle sigue en 0)', JSON.stringify(s8));
    check((await stock('DUP-0001')) === 3, '8) el otro producto con el código repetido no se toca');
    const shown8 = await page.evaluate(() => ['BEB-0001', 'DUP-0002', 'CERO-001'].map((s) => state.products.find((p) => p.sku === s)?.stock));
    check(JSON.stringify(shown8) === JSON.stringify([9, 3, 0]), '8) la pantalla muestra las existencias ya descontadas', JSON.stringify(shown8));
    await page.evaluate(() => openDiagnostics());
    await page.waitForSelector('#diagDialog[open]', { timeout: 5000 }).catch(() => {});
    const diagText = await page.locator('#diagBody').innerText().catch(() => '');
    check(/Códigos repetidos \(1\)/.test(diagText) && /Existencia negativa \(1\)/.test(diagText), '8) el diagnóstico muestra el código repetido y la existencia negativa que ya había', diagText.slice(0, 160));
    check((await stock('DUP-0001')) === 3 && (await stock('DUP-0002')) === 3 && (await stock('NEG-001')) === -2, '8) el diagnóstico no corrige nada solo');
    await page.click('#closeDiagBtn').catch(() => {});

    // 8b) Llegó mercancía: se registra la entrada desde la misma ventana y se vende
    await scan('555');
    await page.waitForSelector('#noStockDialog[open]', { timeout: 4000 });
    await page.fill('#noStockQty', '4');
    await page.click('#noStockForm button[type="submit"]');
    await page.waitForFunction(() => state.cart.some((l) => l.sku === 'CERO-001'), null, { timeout: 6000 }).catch(() => {});
    check((await stock('CERO-001')) === 4, '8b) "Registrar entrada" suma lo que llegó en la base', String(await stock('CERO-001')));
    check(await page.evaluate(() => state.cart.some((l) => l.sku === 'CERO-001' && l.qty === 1)), '8b) y el producto entra al ticket');
    const ent8 = (await call('history', { kind: 'moves', from: '2000-01-01T00:00:00Z', to: '' }, (await call('login', { code: '1234' })).sessionToken)).rows.filter((m) => m.sku === 'CERO-001');
    check(ent8.length === 1 && ent8[0].type === 'entrada_compra' && ent8[0].quantity === 4 && ent8[0].stockBefore === 0 && ent8[0].stockAfter === 4, '8b) queda su movimiento de entrada (0 -> 4)', JSON.stringify(ent8.map((m) => [m.type, m.quantity])));
    // 8c) Mientras el ticket esperaba alguien sacó la mercancía: al cobrar se rechaza todo
    const chicle = await call('__test_get_product', { sku: 'CERO-001' });
    await call('__test_put_product', { ...chicle, stock: 0 });
    const sales8 = await page.evaluate(() => state.sales.length);
    await pay(page);
    await page.waitForSelector('#noStockDialog[open]', { timeout: 6000 }).catch(() => {});
    check((await page.locator('#noStockDialog[open]').count()) > 0, '8c) al cobrar sin existencia avisa y ofrece registrar la entrada');
    check((await stock('CERO-001')) === 0, '8c) la base no descuenta nada');
    check(await page.evaluate((n) => state.sales.length === n && state.cart.length > 0, sales8), '8c) no se guarda la venta y el ticket sigue ahí');
    await page.click('#cancelNoStockBtn').catch(() => {});
    await page.evaluate(() => { state.cart = []; clearCartDraft(); renderCart(); show('pos'); });
    await page.click('#closeDiagBtn').catch(() => {});
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    console.log('\n9) Historial: 30 días en pantalla y cualquier fecha con el filtro');
    await seed();
    const daysAgo = (n) => new Date(Date.now() - n * 864e5).toISOString();
    await call('__test_put_item', { store: 'sales', id: 'S-HACE-60', data: { id: 'S-HACE-60', timestamp: daysAgo(60), itemsJson: '[]', total: 77, paymentMethod: 'Efectivo', user: 'Admin' } });
    await call('__test_put_item', { store: 'sales', id: 'S-AYER', data: { id: 'S-AYER', timestamp: daysAgo(1), itemsJson: '[]', total: 5, paymentMethod: 'Efectivo', user: 'Admin' } });
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    await page.evaluate(() => show('sales'));
    await page.waitForTimeout(400);
    check((await page.locator('#salesTable', { hasText: 'S-AYER' }).count()) > 0, '9) la venta de ayer se ve sin filtrar');
    check((await page.locator('#salesTable', { hasText: 'S-HACE-60' }).count()) === 0, '9) por defecto se muestran los últimos 30 días');
    const d70 = await page.evaluate(() => { const d = new Date(); d.setDate(d.getDate() - 70); return localDay(d); });
    await page.fill('.history-range[data-kind="sales"] [data-range-from]', d70);
    await page.dispatchEvent('.history-range[data-kind="sales"] [data-range-from]', 'change');
    await page.waitForTimeout(1200);
    check((await page.locator('#salesTable', { hasText: 'S-HACE-60' }).count()) > 0, '9) con el filtro aparece la venta de hace 60 días (no se borró)');
    check((await page.locator('#salesTable', { hasText: 'S-AYER' }).count()) > 0, '9) y también las recientes');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    console.log('\n11) Tickets: venta, Corte X y Corte Z con el mismo formato y las mismas opciones (57 mm)');
    await seed();
    await call('__test_put_item', { store: 'cash_cuts', id: 'CORTEZ-VIEJO', data: { id: 'CORTEZ-VIEJO', type: 'z', timestamp: daysAgo(3), periodStart: daysAgo(3.5), periodEnd: daysAgo(3), openingAmount: 300, total: 0, salesCount: 0, payments: {}, user: 'Luis Viejo' } });
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    await openCash(page);
    await page.evaluate(() => show('personalization'));
    await page.click('[data-design-tab="print"]');
    await page.waitForTimeout(300);
    const flagsPerDoc = await page.evaluate(() => ['sale', 'cutX', 'cutZ'].map((d) => PRINT_FLAGS.filter(([k]) => document.getElementById(`print_${d}${k}`)).length));
    check(JSON.stringify(flagsPerDoc) === JSON.stringify([10, 10, 10]), '11) los tres tickets tienen las mismas 10 opciones', JSON.stringify(flagsPerDoc));
    await page.selectOption('#print_printPaperWidth', '57');
    await page.check('#print_printCompact');
    await page.check('#print_cutZShowIva');
    await page.dispatchEvent('#print_cutZShowIva', 'change');
    const shots = process.env.TICKET_SHOTS;
    for (const d of ['sale', 'cutX', 'cutZ']) {
      await page.click(`[data-print-preview="${d}"]`);
      await page.waitForTimeout(200);
      const txt = await page.locator('#printPreview').innerText();
      check(txt.length > 20, `11) vista previa de ${d} se genera`);
      if (d === 'cutZ') check(/IVA/.test(txt), '11) una opción marcada solo para el Corte Z aparece en el Corte Z');
      if (d === 'cutX') check(!/IVA/.test(txt), '11) y no aparece en el Corte X');
      if (shots) await page.locator('#printPreview').screenshot({ path: `${shots}/ticket-${d}.png` }).catch(() => {});
    }
    await page.evaluate(() => document.getElementById('designForm').requestSubmit());
    await page.waitForTimeout(1200);
    const saved11 = (await dataNow()).settings || {};
    check(saved11.printPaperWidth === '57' && saved11.printCompact === true && saved11.cutZShowIva === true && saved11.cutXShowIva === false, '11) las opciones se guardan', JSON.stringify({ p: saved11.printPaperWidth, c: saved11.printCompact, z: saved11.cutZShowIva, x: saved11.cutXShowIva }));
    await page.evaluate(() => viewCashCut('CORTEZ-VIEJO'));
    await page.waitForSelector('#viewCutDialog[open]', { timeout: 5000 }).catch(() => {});
    const cutTxt = await page.locator('#viewCutBody').innerText().catch(() => '');
    check(/Luis Viejo/.test(cutTxt), '11) un corte viejo se muestra con SU usuario (no el de hoy)', cutTxt.slice(0, 120));
    check(/Fondo inicial/.test(cutTxt) && /Efectivo esperado/.test(cutTxt), '11) el corte muestra fondo inicial y efectivo esperado');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    console.log('\n12) Licencia: aviso de 3 días, bloqueo (con corte permitido) y código por teléfono');
    await seed();
    await call('__test_license', { days: 2, enforce: true });
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await login(page);
    await openCash(page);
    await page.evaluate(() => refreshLicense());
    await page.waitForTimeout(400);
    const banner12 = await page.locator('#licenseBanner').innerText().catch(() => '');
    check(/vence el/.test(banner12) && /55 4297 3399/.test(banner12) && /Monto/.test(banner12), '12) aviso: el encargado ve fecha, monto y contacto', banner12);
    await call('__test_license', { days: 0, enforce: true });
    await page.evaluate(() => refreshLicense());
    await page.waitForTimeout(400);
    check(await page.locator('#licenseOverlay').isVisible(), '12) con el bloqueo encendido y vencida, sale la pantalla de suspensión');
    const before12 = await stock('BEB-0001');
    const r12 = await call('checkout', { clientId: 'S-BLOQ', items: [{ sku: 'BEB-0001', qty: 1 }], payments: { Efectivo: 12.5 } }, (await call('login', { code: '1234' })).sessionToken);
    check(r12.ok === false && /BLOQUEO/.test(r12.error || ''), '12) suspendido: no se puede cobrar', JSON.stringify(r12));
    check((await stock('BEB-0001')) === before12, '12) suspendido: el inventario no cambia');
    await page.click('#licenseCutBtn');
    await page.waitForTimeout(400);
    check(!(await page.locator('#licenseOverlay').isVisible()) && (await page.locator('#licenseBanner').isVisible()), '12) se puede ir al corte (queda solo la barra roja)');
    await page.click('#cashCutXBtn');
    await page.waitForTimeout(1200);
    check(((await dataNow()).cashCuts || []).some((c) => c.type === 'x'), '12) suspendido: el Corte X sí se puede hacer');
    await page.evaluate(() => show('pos'));
    await page.waitForTimeout(300);
    await page.evaluate(() => refreshLicense());
    await page.waitForTimeout(300);
    await page.fill('#licenseCodeInput', 'ABCD1234');
    await page.click('#licenseCodeBtn');
    await page.waitForTimeout(500);
    check(await page.locator('#licenseOverlay').isVisible(), '12) un código equivocado no desbloquea');
    const code12 = (await call('__test_unlock_code')).code;
    await page.fill('#licenseCodeInput', code12);
    await page.click('#licenseCodeBtn');
    await page.waitForTimeout(600);
    check(!(await page.locator('#licenseOverlay').isVisible()), '12) el código por teléfono desbloquea');
    await sellByScan('111');
    check((await stock('BEB-0001')) === before12 - 1, '12) después del código se vuelve a cobrar y descuenta');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();
    // el cajero ve un aviso simple
    await seed();
    await call('__test_license', { days: 1, enforce: true });
    const boss12 = await call('login', { code: '1234' });
    await call('save_user', { username: '2001', password: '2001', displayName: 'Ana', role: 'cajero' }, boss12.sessionToken);
    ({ page, errors, context } = await newPage(browser));
    await page.fill('#authCode', '2001');
    await page.press('#authCode', 'Enter');
    await page.waitForFunction(() => !document.body.classList.contains('locked'), null, { timeout: 8000 });
    await page.evaluate(() => { if (state.view === 'home') show('pos'); }); // v0.2.24: al entrar se ve Inicio
    await page.evaluate(() => refreshLicense());
    await page.waitForTimeout(400);
    const bannerC = await page.locator('#licenseBanner').innerText().catch(() => '');
    check(/Avísale al encargado/.test(bannerC) && !/Monto/.test(bannerC), '12) el cajero ve "Avísale al encargado" (sin montos)', bannerC);
    await context.close();

    // v0.2.17: usuarios de la caja desde el panel. El PIN llega dentro de la orden y se aplica en la caja.
    console.log('\n13) Usuarios desde el panel: PIN nuevo, rol y desactivar; cobro y corte siguen igual');
    await seed();
    const boss13 = await call('login', { code: '1234' });
    await call('save_user', { username: '2001', password: '2001', displayName: 'Ana', role: 'cajero' }, boss13.sessionToken);
    const ana = (await call('__test_user_uid', { username: '2001' })).uid;
    check(/^U-/.test(ana), '13) cada usuario tiene su identificador interno (no es el PIN)', ana);
    const prods13 = JSON.stringify([await call('__test_get_product', { sku: 'BEB-0001' }), await call('__test_get_product', { sku: 'P1759000000000ABC' })]);
    const pinCmd = { id: '77777777-aaaa-4bbb-8ccc-000000000001', type: 'user_save', payload: { uid: ana, old: { display_name: 'Ana', role: 'cajero', active: true }, display_name: 'Ana López', role: 'encargado', has_pin: true, pin: '2468' } };
    check((await call('__test_apply_command', pinCmd)).status === 'aplicado', '13) la caja aplica el PIN nuevo y el rol');
    check((await call('__test_apply_command', pinCmd)).status === 'aplicado', '13) la misma orden repetida no hace nada dos veces');
    check((await call('__test_user_uid', { username: '2468' })).uid === ana, '13) es el mismo usuario con otro PIN');
    check(!(await call('login', { code: '2001' })).sessionToken, '13) el PIN viejo ya no entra');
    const stale13 = await call('__test_apply_command', { id: '77777777-aaaa-4bbb-8ccc-000000000002', type: 'user_save', payload: { uid: ana, old: { display_name: 'Ana', role: 'cajero', active: true }, display_name: 'Otra', role: 'cajero' } });
    check(stale13.status === 'rechazado', '13) un cambio con datos viejos se rechaza', JSON.stringify(stale13));
    const dupPin = await call('__test_apply_command', { id: '77777777-aaaa-4bbb-8ccc-000000000003', type: 'user_save', payload: { display_name: 'Beto', role: 'cajero', has_pin: true, pin: '1234' } });
    check(dupPin.status === 'rechazado', '13) un PIN que ya usa otro usuario se rechaza', JSON.stringify(dupPin));
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await page.fill('#authCode', '2468');
    await page.press('#authCode', 'Enter');
    await page.waitForFunction(() => !document.body.classList.contains('locked'), null, { timeout: 8000 });
    await page.evaluate(() => { if (state.view === 'home') show('pos'); }); // v0.2.24: al entrar se ve Inicio
    check(await page.evaluate(() => state.user && state.user.role === 'encargado' && state.user.displayName === 'Ana López'), '13) entra con el PIN nuevo, con su nombre y rol nuevos');
    await openCash(page);
    await sellByScan('111');
    check((await stock('BEB-0001')) === 9, '13) cobra y descuenta exacto');
    await page.evaluate(() => show('cashcut'));
    await page.click('#cashCutXBtn');
    await page.waitForTimeout(1200);
    d = await dataNow();
    check((d.cashCuts || []).some((c) => c.type === 'x' && c.total === 12.5), '13) hace su Corte X');
    const off13 = await call('__test_apply_command', { id: '77777777-aaaa-4bbb-8ccc-000000000004', type: 'user_save', payload: { uid: ana, old: { display_name: 'Ana López', role: 'encargado', active: true }, display_name: 'Ana López', role: 'encargado', active: false } });
    check(off13.status === 'aplicado', '13) la caja desactiva al usuario');
    check(!(await call('login', { code: '2468' })).sessionToken, '13) un usuario desactivado ya no entra');
    const lastAdmin = await call('__test_apply_command', { id: '77777777-aaaa-4bbb-8ccc-000000000005', type: 'user_save', payload: { uid: (await call('__test_user_uid', { username: '1234' })).uid, old: { role: 'admin', active: true }, display_name: 'Jefe', role: 'admin', active: false } });
    check(lastAdmin.status === 'rechazado', '13) no deja la caja sin administrador activo', JSON.stringify(lastAdmin));
    const after13 = JSON.parse(prods13); after13[0].stock -= 1;
    const now13 = [await call('__test_get_product', { sku: 'BEB-0001' }), await call('__test_get_product', { sku: 'P1759000000000ABC' })];
    check(JSON.stringify(now13.map((p) => [p.name, p.barcode, p.stock])) === JSON.stringify(after13.map((p) => [p.name, p.barcode, p.stock])), '13) productos, códigos y existencias intactos (solo bajó lo vendido)');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // Falla encontrada: con ~2 meses de historial la copia del navegador llenaba su límite y la app dejaba de abrir.
    console.log('\n10) Volumen: 7,000 ventas (~2 meses) y una copia vieja casi llena en el navegador');
    await seed();
    await call('__test_bulk_sales', { n: 7000 });
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await page.evaluate(() => { try { localStorage.setItem('tiendaInventarioCacheV2', 'x'.repeat(4500000)); } catch (_) {} });
    const t10 = Date.now();
    await page.fill('#authCode', '1234');
    await page.press('#authCode', 'Enter');
    const in10 = await page.waitForFunction(() => !document.body.classList.contains('locked'), null, { timeout: 30000 }).then(() => true).catch(() => false);
    check(in10, `10) la app abre con 7,000 ventas acumuladas (${Math.round((Date.now() - t10) / 100) / 10} s)`);
    if (in10) {
      await page.evaluate(() => { if (state.view === 'home') show('pos'); }); // v0.2.24: al entrar se ve Inicio
      await openCash(page);
      await sellByScan('111');
      check((await stock('BEB-0001')) === 9, '10) la base descuenta');
      check(await page.evaluate(() => state.products.find((p) => p.sku === 'BEB-0001')?.stock) === 9, '10) la pantalla muestra lo descontado');
      const chars = await page.evaluate(() => Object.keys(localStorage).reduce((a, k) => a + (localStorage.getItem(k) || '').length, 0));
      check(chars < 1000000, '10) la copia del navegador quedó pequeña (se borró la vieja)', `${chars} caracteres`);
    }
    // 11) Orden del panel web (Fase 4): cambia datos, la pantalla se entera y la existencia no se mueve
    if (in10) {
      await page.evaluate(() => pollRemoteChanges()); // linea base
      await tapProduct(page, 'BEB-0001');
      const before = await call('__test_get_product', { sku: 'BEB-0001' });
      const other = await call('__test_get_product', { sku: 'P1759000000000ABC' });
      const sales = await page.evaluate(() => state.sales.length);
      const next = Number(before.price) + 5;
      const order = (after, was) => ({ id: 'c1', type: 'product_edit', payload: { internal_id: 'BEB-0001', before: was, after } });
      const applied = await call('__test_apply_command', order({ price: next, cost: 3 }, { price: before.price, cost: before.cost }));
      check(applied.status === 'aplicado', '11) la caja aplica la orden del panel', JSON.stringify(applied));
      const rejected = await call('__test_apply_command', order({ stock: 500 }, { stock: before.stock }));
      check(rejected.status === 'rechazado', '11) una orden que pide cambiar la existencia se rechaza');
      await page.evaluate(() => pollRemoteChanges());
      const after = await call('__test_get_product', { sku: 'BEB-0001' });
      check(Number(after.price) === next && Number(after.cost) === 3, '11) precio y costo nuevos en la base');
      check(after.stock === before.stock, '11) la existencia no cambia con la orden', `${before.stock} -> ${after.stock}`);
      check(after.name === before.name && after.barcode === before.barcode && after.sku === before.sku, '11) nombre, código e identificador intactos');
      check(JSON.stringify(await call('__test_get_product', { sku: 'P1759000000000ABC' })) === JSON.stringify(other), '11) los demás productos quedan intactos');
      check(await page.evaluate((n) => state.products.find((p) => p.sku === 'BEB-0001')?.price === n, next), '11) la pantalla toma el precio nuevo');
      check(await page.evaluate((n) => state.cart.find((l) => l.sku === 'BEB-0001')?.price === n, next), '11) el ticket en curso se actualiza');
      check(await page.evaluate((n) => state.sales.length === n, sales), '11) las ventas quedan intactas');

      // 11b) Entrada desde el panel: suma sobre la existencia de HOY y no cuenta doble
      const base = await call('__test_get_product', { sku: 'BEB-0001' });
      const move = { id: '44444444-aaaa-4bbb-8ccc-000000000001', type: 'stock_move', payload: { internal_id: 'BEB-0001', type: 'entrada_compra', quantity: 6, reason: 'Compra', by: 'dueno@correo.com' } };
      check((await call('__test_apply_command', move)).status === 'aplicado', '11b) la caja aplica la entrada del panel');
      await call('__test_apply_command', move);
      await page.evaluate(() => pollRemoteChanges());
      const moved = await call('__test_get_product', { sku: 'BEB-0001' });
      check(moved.stock === base.stock + 6, '11b) la entrada suma una sola vez en la base', `${base.stock} -> ${moved.stock}`);
      check(await page.evaluate((n) => state.products.find((p) => p.sku === 'BEB-0001')?.stock === n, base.stock + 6), '11b) la pantalla muestra la existencia nueva');
      check(moved.name === base.name && moved.barcode === base.barcode && moved.price === base.price, '11b) nombre, código y precio intactos');
      const out = { ...move, id: '44444444-aaaa-4bbb-8ccc-000000000002', payload: { ...move.payload, type: 'merma', quantity: 2 } };
      await call('__test_apply_command', out);
      check((await call('__test_get_product', { sku: 'BEB-0001' })).stock === base.stock + 4, '11b) la merma resta');

      // 11c) Desactivar desde el panel: sale de la venta sin borrarse
      const off = (active) => ({ id: 'x', type: 'product_active', payload: { internal_id: 'P1759000000000ABC', active } });
      check((await call('__test_apply_command', off(false))).status === 'aplicado', '11c) la caja desactiva el producto');
      await page.evaluate(() => pollRemoteChanges());
      check(await page.evaluate(() => !productsInCategory('Bebidas').some((p) => p.sku === 'P1759000000000ABC')), '11c) ya no aparece en la venta');
      const offP = await call('__test_get_product', { sku: 'P1759000000000ABC' });
      check(offP.stock === other.stock && offP.name === other.name, '11c) conserva existencia y nombre');
      await call('__test_apply_command', off(true));
      await page.evaluate(() => pollRemoteChanges());
      check(await page.evaluate(() => productsInCategory('Bebidas').some((p) => p.sku === 'P1759000000000ABC')), '11c) al activarlo vuelve a la venta');

      // 11d) Alta desde el panel: nace con existencia 0 y respeta los códigos únicos
      await call('__test_put_item', { store: 'categories', id: 'CAT-BOT', data: { id: 'CAT-BOT', name: 'Botanas', active: true } });
      const count0 = await page.evaluate(() => state.products.length);
      const alta = (id, barcode) => ({ id, type: 'product_create', payload: { barcode, name: 'Papas 45 g', category: 'Botanas', cost: 10, price: 18, min_stock: 2 } });
      check((await call('__test_apply_command', alta('55555555-aaaa-4bbb-8ccc-000000000001', '7501234'))).status === 'aplicado', '11d) la caja da de alta el producto del panel');
      const dupe = await call('__test_apply_command', alta('55555555-aaaa-4bbb-8ccc-000000000002', '0111'));
      check(dupe.status === 'rechazado' && dupe.result.includes('Agua'), '11d) un código que ya existe (con ceros) se rechaza', JSON.stringify(dupe));
      await page.evaluate(() => pollRemoteChanges());
      const nuevo = await page.evaluate(() => state.products.find((p) => p.barcode === '7501234'));
      check(nuevo && nuevo.stock === 0 && nuevo.price === 18, '11d) aparece en la pantalla con existencia 0', JSON.stringify(nuevo));
      check(await page.evaluate((n) => state.products.length === n + 1, count0), '11d) solo se agrega uno');
      check((await call('__test_get_product', { sku: 'BEB-0001' })).stock === base.stock + 4, '11d) los demás productos quedan intactos');
      check(await page.evaluate((n) => state.sales.length === n, sales), '11d) las ventas quedan intactas');

      // 11e) Renombrar una categoría desde el panel (v0.2.16): cambia SOLO la categoría de sus productos
      await page.evaluate(() => { state.cart = []; clearCartDraft(); renderCart(); }); // el ticket del caso 11 no se cobra
      const catId = await page.evaluate(() => state.categories.find((c) => c.name === 'Bebidas')?.id || '');
      if (!catId) await call('__test_put_item', { store: 'categories', id: 'CAT-BEB', data: { id: 'CAT-BEB', name: 'Bebidas', active: true } });
      const bebId = catId || 'CAT-BEB';
      const prods0 = await page.evaluate(() => state.products.map((p) => ({ ...p })));
      const bebidas0 = await Promise.all(prods0.filter((p) => p.category === 'Bebidas').map((p) => call('__test_get_product', { sku: p.sku })));
      const others0 = await Promise.all(prods0.filter((p) => p.category !== 'Bebidas').map((p) => call('__test_get_product', { sku: p.sku })));
      const ren = (id, from, to) => ({ id, type: 'catalog_save', payload: { kind: 'category', id: bebId, old_name: from, name: to, by: 'dueno@correo.com' } });
      const r1 = await call('__test_apply_command', ren('66666666-aaaa-4bbb-8ccc-000000000001', 'Bebidas', 'Bebidas frías'));
      check(r1.status === 'aplicado', '11e) la caja aplica el cambio de nombre de la categoría', JSON.stringify(r1));
      const dupCat = await call('__test_apply_command', { id: '66666666-aaaa-4bbb-8ccc-000000000002', type: 'catalog_save', payload: { kind: 'category', name: 'botanas' } });
      check(dupCat.status === 'rechazado' && dupCat.result.includes('Ya existe'), '11e) un nombre repetido se rechaza', JSON.stringify(dupCat));
      await page.evaluate(() => pollRemoteChanges());
      let renOk = bebidas0.length > 0;
      for (const b of bebidas0) {
        const a = await call('__test_get_product', { sku: b.sku });
        if (a.category !== 'Bebidas frías' || a.stock !== b.stock || a.price !== b.price || a.cost !== b.cost || a.name !== b.name || a.barcode !== b.barcode || a.active !== b.active) renOk = false;
      }
      check(renOk, '11e) sus productos cambian de categoría con precio, código, nombre y existencia intactos', `${bebidas0.length} productos`);
      let othersOk = true;
      for (const b of others0) if (JSON.stringify(await call('__test_get_product', { sku: b.sku })) !== JSON.stringify(b)) othersOk = false;
      check(othersOk, '11e) los productos de otras categorías quedan idénticos');
      check(await page.evaluate(() => state.categories.some((c) => c.name === 'Bebidas frías') && productsInCategory('Bebidas frías').some((p) => p.sku === 'BEB-0001')), '11e) la pantalla ve la categoría nueva con sus productos');
      check(await page.evaluate((n) => state.sales.length === n, sales), '11e) las ventas quedan intactas');
      const s11e = await stock('BEB-0001');
      await sellByScan('111');
      check((await stock('BEB-0001')) === s11e - 1, '11e) se sigue vendiendo y descontando con la categoría nueva');
      await call('__test_apply_command', ren('66666666-aaaa-4bbb-8ccc-000000000003', 'Bebidas frías', 'Bebidas'));
      await page.evaluate(() => pollRemoteChanges());
      check((await call('__test_get_product', { sku: 'BEB-0001' })).category === 'Bebidas', '11e) se puede regresar al nombre anterior');

      // 11f) Kardex por producto: muestra sus movimientos y no cambia nada
      const k0 = await call('__test_get_product', { sku: 'BEB-0001' });
      await page.evaluate(() => show('kardex'));
      await page.waitForSelector('#view-kardex:not(.hide)', { timeout: 4000 });
      await page.fill('#kardexSearch', '0111');
      await page.press('#kardexSearch', 'Enter'); // v0.2.24: un solo campo; Enter consulta (30 días por defecto)
      await page.waitForFunction(() => document.querySelectorAll('#kardexTable tbody tr').length > 0, null, { timeout: 6000 });
      const kTxt = await page.locator('#kardexTable').innerText();
      check(['Venta', 'Entrada', 'Merma'].every((t) => kTxt.includes(t)), '11f) el kardex muestra ventas, entradas y mermas del producto');
      check(!kTxt.includes('Papas 45 g'), '11f) solo trae movimientos de ese producto');
      const kSum = await page.locator('#kardexSummary').innerText();
      check(kSum.includes(String(k0.stock)), '11f) el resumen muestra la existencia actual', kSum.replace(/\s+/g, ' '));
      check(JSON.stringify(await call('__test_get_product', { sku: 'BEB-0001' })) === JSON.stringify(k0), '11f) consultar no cambia el producto');
      await page.evaluate(() => show('pos'));

      // 11g) Atajos: F6 deja el ticket en espera, F9 cobra y F10 abre el corte
      await tapProduct(page, 'BEB-0001');
      const held0 = await page.evaluate(() => state.heldTickets.length);
      await page.keyboard.press('F6');
      check(await page.evaluate((n) => state.heldTickets.length === n + 1 && state.cart.length === 0, held0), '11g) F6 deja el ticket en espera');
      await page.evaluate(() => resumeHeldTicket(state.heldTickets[0].id));
      check(await page.evaluate((n) => state.heldTickets.length === n && state.cart.length === 1, held0), '11g) el ticket en espera se recupera completo');
      const s11g = await stock('BEB-0001');
      const sales11g = await page.evaluate(() => state.sales.length);
      await page.keyboard.press('F9');
      check(await page.evaluate(() => state.view === 'checkout'), '11g) F9 abre el cobro');
      await page.keyboard.press('F9');
      await page.waitForFunction(() => state.cart.length === 0, null, { timeout: 6000 }).catch(() => {});
      check((await stock('BEB-0001')) === s11g - 1, '11g) F9 otra vez cobra y descuenta una sola vez', `${s11g} -> ${await stock('BEB-0001')}`);
      check(await page.evaluate((n) => state.sales.length === n + 1, sales11g), '11g) queda una venta');
      await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
      await page.evaluate(() => { document.querySelectorAll('dialog[open]').forEach((d) => d.close()); show('pos'); });
      await page.keyboard.press('F9');
      check(await page.evaluate(() => state.view === 'pos'), '11g) F9 con el ticket vacío no abre el cobro');
      await page.keyboard.press('F10');
      check(await page.evaluate(() => state.view === 'cashcut'), '11g) F10 abre el corte de caja');
      await page.evaluate(() => show('pos'));
    }
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    console.log('\n14) Sin existencia con un cajero: la entrada pide el PIN de un encargado o administrador');
    await seed([product('CERO-002', '557', 'Paleta', 6, 0)]);
    const boss14 = await call('login', { code: '1234' });
    await call('save_user', { username: '2001', password: '2001', displayName: 'Ana', role: 'cajero' }, boss14.sessionToken);
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await page.fill('#authCode', '2001');
    await page.press('#authCode', 'Enter');
    await page.waitForFunction(() => !document.body.classList.contains('locked'), null, { timeout: 8000 });
    await page.evaluate(() => { if (state.view === 'home') show('pos'); }); // v0.2.24: al entrar se ve Inicio
    await openCash(page);
    await page.fill('#scanInput', '557');
    await page.press('#scanInput', 'Enter');
    await page.waitForSelector('#noStockDialog[open]', { timeout: 4000 }).catch(() => {});
    check((await page.locator('#noStockDialog[open]').count()) > 0, '14) el cajero ve "Sin existencia"');
    await page.fill('#noStockQty', '2');
    await page.click('#noStockForm button[type="submit"]');
    await page.waitForSelector('#supervisorDialog[open]', { timeout: 4000 }).catch(() => {});
    check((await page.locator('#supervisorDialog[open]').count()) > 0, '14) pide el PIN de un encargado o administrador');
    await page.fill('#supervisorCode', '2001');
    await page.press('#supervisorCode', 'Enter');
    await page.waitForTimeout(900);
    check((await stock('CERO-002')) === 0, '14) el PIN de un cajero no autoriza la entrada');
    await page.fill('#supervisorCode', '1234');
    await page.press('#supervisorCode', 'Enter');
    await page.waitForFunction(() => state.cart.some((l) => l.sku === 'CERO-002'), null, { timeout: 6000 }).catch(() => {});
    check((await stock('CERO-002')) === 2, '14) con el PIN del administrador entra la mercancía', String(await stock('CERO-002')));
    const m14 = (await call('history', { kind: 'moves', from: '2000-01-01T00:00:00Z', to: '' }, boss14.sessionToken)).rows.filter((m) => m.sku === 'CERO-002');
    check(m14.length === 1 && m14[0].user === 'Ana' && m14[0].authorizedBy === 'Admin', '14) el movimiento dice quién la registró y quién autorizó', JSON.stringify(m14.map((m) => [m.user, m.authorizedBy])));
    if (await page.locator('#lowStockDialog[open]').count()) await page.click('#lowStockOkBtn'); // queda 1: aviso de inventario bajo
    await pay(page);
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    await page.waitForTimeout(600);
    check((await stock('CERO-002')) === 1, '14) se cobra y descuenta exacto (2 -> 1)');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // Falla reportada: F2/F4 tardaban varios segundos con meses de historial
    console.log('\n15) Rapidez: F2 y F4 con 470 productos y 5,000 movimientos');
    await call('__test_reset');
    for (let i = 0; i < 470; i++) await call('__test_put_product', product('V' + (1000 + i), String(7500000000000 + i), 'Producto ' + i, 10, 5));
    await call('__test_bulk_moves', { n: 5000, sku: 'V1000' });
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    await openCash(page).catch(() => {});
    const timeKey = async (key, sel) => {
      const t = Date.now();
      await page.keyboard.press(key);
      await page.waitForSelector(sel + ':not(.hide)', { timeout: 30000 });
      await page.waitForFunction(() => !document.querySelector('#movesTable') || state.view !== 'movements' || document.querySelectorAll('#movesTable tbody tr').length > 0, null, { timeout: 30000 });
      await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
      return Date.now() - t;
    };
    await timeKey('F4', '#view-movements'); // la primera vez trae el historial de 30 días (en segundo plano)
    await page.waitForFunction(() => state.range && state.range.moves && state.range.moves.key && !state.range.moves.pendingKey, null, { timeout: 30000 });
    await timeKey('F1', '#view-pos');
    const t15 = [];
    for (let i = 0; i < 3; i++) { t15.push(await timeKey('F4', '#view-movements')); t15.push(await timeKey('F2', '#view-design')); await timeKey('F1', '#view-pos'); }
    check(Math.max(...t15) < 1500, `15) F4 y F2 abren rápido (máximo ${Math.max(...t15)} ms)`, JSON.stringify(t15));
    await page.keyboard.press('F4');
    await page.waitForSelector('#view-movements:not(.hide)');
    const rows15 = await page.locator('#movesTable tbody tr').count();
    check(rows15 === 200, '15) Movimientos dibuja las 200 filas más recientes', String(rows15));
    check(await page.evaluate(() => document.querySelectorAll('#productsTable tbody tr').length === 0), '15) no dibuja la tabla de productos que no se ve');
    await page.click('[data-more-rows="moves"]');
    check((await page.locator('#movesTable tbody tr').count()) === 400, '15) "Mostrar más" agrega 200 filas');
    const csv15 = await page.evaluate(() => rangeRows('moves', state.moves).length);
    check(csv15 >= 4000, '15) el historial completo del periodo sigue disponible (filtro y archivo)', String(csv15));
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // Reportes de tienda: "el flan desapareció" (merma en vez de entrada, sin saber quién) y
    // "los bimbuñuelos no aparecen" (se buscaban sin ñ)
    console.log('\n16) Quién hizo cada cambio, motivo en salidas y mermas, aviso al guardar y búsqueda sin acentos');
    await seed([product('BIM-0001', '7501030472698', 'Bimbuñuelos', 22, 5), product('FLA-0001', '7501020510041', 'Flan lala', 10, 9)]);
    await call('save_catalog', { kind: 'category', name: 'Bebidas' }, (await call('login', { code: '1234' })).sessionToken);
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await login(page);
    await openCash(page).catch(() => {});
    await page.fill('#saleSearchInput', 'bimbunuelos');
    await page.evaluate(() => renderSaleSearch());
    check(await page.locator('#saleSearchResults [data-add="BIM-0001"]').count() === 1, '16) buscar "bimbunuelos" (sin ñ) encuentra "Bimbuñuelos"');
    await page.fill('#saleSearchInput', '');
    await page.evaluate(() => renderSaleSearch());
    const token16 = (await call('login', { code: '1234' })).sessionToken;
    const moves16 = async (sku) => (await call('history', { kind: 'moves', from: '2000-01-01T00:00:00Z', to: '' }, token16)).rows.filter((m) => m.sku === sku);
    await page.evaluate(() => { show('movements'); });
    await page.waitForSelector('#view-movements:not(.hide)');
    const pick16 = async (sku, qty, type) => {
      await page.evaluate(([t]) => setMoveType(t), [type]);
      // v0.2.24: el producto se escanea (las listas por categoría quedan plegadas como respaldo)
      const code16 = await page.evaluate((k) => state.products.find((p) => p.sku === k)?.barcode || k, sku);
      await page.fill('#moveScan', code16);
      await page.press('#moveScan', 'Enter');
      await page.waitForFunction((k) => document.getElementById('moveSku').value === k, sku, { timeout: 4000 });
      await page.fill('#moveQty', String(qty));
    };
    // v0.2.20: en Entrada/Salida/Merma el producto se ve con su código antes del nombre
    await pick16('FLA-0001', 9, 'merma');
    const opt16 = await page.evaluate(() => document.querySelector('#moveSku option:checked')?.textContent || '');
    const card16 = await page.locator('#moveProductCard').innerText();
    check(/Flan lala/.test(card16) && /7501020510041/.test(card16) && /Existencia actual: 9/.test(card16), 'v0.2.24) al escanear sale la tarjeta con nombre, código y existencia actual', card16);
    check(/de 9 a 0/.test(await page.locator('#movePreview').innerText()), 'v0.2.24) antes de guardar dice "La existencia pasa de 9 a 0"');
    check(/^7501020510041 · Flan lala · .* · existencia 9$/.test(opt16), '16) el producto se elige con su código antes del nombre', opt16);
    // merma sin motivo: no se registra
    await page.evaluate(() => document.getElementById('movementForm').requestSubmit());
    await page.waitForTimeout(500);
    check((await stock('FLA-0001')) === 9 && (await page.locator('#confirmDialog[open]').count()) === 0, '16) una merma sin motivo no se registra');
    // con motivo: pide confirmar diciendo cómo queda la existencia; si se cancela, nada cambia
    await page.fill('#moveReason', 'Caducado');
    await page.evaluate(() => document.getElementById('movementForm').requestSubmit());
    await page.waitForSelector('#confirmDialog[open]', { timeout: 4000 }).catch(() => {});
    const conf16 = await page.locator('#confirmMessage').innerText().catch(() => '');
    check(/Merma de 9/.test(conf16) && /de 9 a 0/.test(conf16) && /7501020510041 · "Flan lala"/.test(conf16), '16) la merma pide confirmar con producto, cantidad y existencia (9 → 0)', conf16);
    await page.click('#cancelConfirmBtn');
    await page.waitForTimeout(300);
    check((await stock('FLA-0001')) === 9 && (await moves16('FLA-0001')).length === 0, '16) al cancelar no se registra nada');
    // entrada de 8: aviso grande con lo que se guardó
    await pick16('FLA-0001', 8, 'entrada_compra');
    await page.evaluate(() => document.getElementById('movementForm').requestSubmit());
    await page.waitForFunction(() => /Flan lala/.test(document.getElementById('moveResult')?.textContent || ''), null, { timeout: 6000 }).catch(() => {});
    const res16 = await page.locator('#moveResult').innerText().catch(() => '');
    check((await stock('FLA-0001')) === 17 && /Entrada/.test(res16) && /7501020510041 Flan lala/.test(res16) && /\+8/.test(res16) && /17/.test(res16), '16) al guardar se ve en grande: "Entrada: Flan lala +8 → existencia 17"', res16);
    // merma confirmada: queda con motivo y usuario
    await pick16('FLA-0001', 2, 'merma');
    await page.fill('#moveReason', 'Caducado');
    await page.evaluate(() => document.getElementById('movementForm').requestSubmit());
    await page.waitForSelector('#confirmDialog[open]', { timeout: 4000 }).catch(() => {});
    await page.click('#acceptConfirmBtn');
    await page.waitForFunction(() => /Merma/.test(document.getElementById('moveResult')?.textContent || ''), null, { timeout: 6000 }).catch(() => {});
    const m16 = (await moves16('FLA-0001')).find((m) => m.type === 'merma');
    check((await stock('FLA-0001')) === 15 && m16 && m16.reason === 'Caducado' && m16.user === 'Admin', '16) la merma queda con su motivo y quién la hizo', JSON.stringify(m16 && [m16.reason, m16.user]));
    check(/Registrados antes/.test(await page.locator('#moveResult').innerText()), '16) el aviso muestra también lo registrado antes');
    check(/Admin/.test(await page.locator('#movesTable').innerText()) && /Caducado/.test(await page.locator('#movesTable').innerText()), '16) la tabla de movimientos muestra usuario y motivo');
    // editar el precio en la caja queda registrado con el cambio y quién lo hizo
    await page.evaluate(() => { show('products'); editProduct('BIM-0001'); });
    await page.fill('#priceInput', '25');
    await page.evaluate(() => document.getElementById('productForm').requestSubmit());
    await page.waitForTimeout(1200);
    const ed16 = (await moves16('BIM-0001')).filter((m) => m.type === 'edicion_producto');
    check(ed16.length === 1 && /Precio: \$22\.00 → \$25\.00/.test(ed16[0].notes) && ed16[0].user === 'Admin', '16) editar el precio queda registrado (Precio: $22.00 → $25.00, Admin)', JSON.stringify(ed16.map((m) => [m.notes, m.user])));
    check((await stock('BIM-0001')) === 5, '16) editar no cambia la existencia');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // Reporte de DELFOS (v0.2.21): "tecleo el código y no lo detecta" y "lo busco, sí está, pero no me deja cobrar con él"
    console.log('\n17) Venta: código tecleado a mano, buscar por código y tocar un producto agrega ESE producto');
    await seed([product('12', '7501234500012', 'bubbalo platano', 3, 10), product('300', '12', 'popotes', 1, 99), product('COC-0001', '7501055300075', 'Coca 600', 18, 10)]);
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await login(page);
    await openCash(page).catch(() => {});
    const qty17 = (sku) => page.evaluate((s) => state.cart.filter((l) => l.sku === s).reduce((a, l) => a + Number(l.qty || 0), 0), sku);
    const typeSlow = async (text) => { for (const ch of text) { await page.keyboard.type(ch); await page.waitForTimeout(250); } };
    // a) con el cursor en un botón, tecleando despacio como una persona
    await page.evaluate(() => document.getElementById('holdTicketBtn').focus());
    await typeSlow('7501055300075');
    const field17 = await page.evaluate(() => $('scanInput').value);
    await page.keyboard.press('Enter');
    await page.waitForTimeout(500);
    check(field17 === '7501055300075' && (await qty17('COC-0001')) === 1, '17) tecleado a mano después de tocar un botón: llega completo y se agrega', field17);
    // b) sin el cursor en ningún campo (se tocó el fondo)
    await page.evaluate(() => document.activeElement && document.activeElement.blur());
    await typeSlow('7501055300075');
    await page.keyboard.press('Enter');
    await page.waitForTimeout(500);
    check((await qty17('COC-0001')) === 2, '17) tecleado a mano sin cursor en el campo: no se pierde el primer número');
    // c) código que no existe: dice cuál leyó
    await page.evaluate(() => document.activeElement && document.activeElement.blur());
    await typeSlow('999888777');
    await page.keyboard.press('Enter');
    check(await toastHas(page, 'No se encontró el código 999888777').then(() => true).catch(() => false), '17) "No se encontró el código 999888777" dice el código que leyó');
    // d) el buscador encuentra por código (completo, con ceros de más o una parte)
    for (const q of ['7501055300075', '007501055300075', '5300075']) {
      await page.fill('#saleSearchInput', q);
      await page.evaluate(() => renderSaleSearch());
      check(await page.locator('#saleSearchResults [data-add="COC-0001"]').count() === 1, `17) el buscador encuentra la Coca con "${q}"`);
    }
    // e) tocar "bubbalo platano" (identificador 12) agrega bubbalo, no "popotes" (código 12)
    await page.fill('#saleSearchInput', 'bubbalo');
    await page.evaluate(() => renderSaleSearch());
    await page.click('#saleSearchResults [data-add="12"]');
    await page.waitForTimeout(400);
    check((await qty17('12')) === 1 && (await qty17('300')) === 0, '17) tocar "bubbalo platano" en la búsqueda agrega bubbalo (no popotes)');
    await page.fill('#saleSearchInput', '');
    await page.evaluate(() => renderSaleSearch());
    await page.click('#cartList [data-inc="12"]');
    await page.waitForTimeout(400);
    check((await qty17('12')) === 2 && (await qty17('300')) === 0, '17) el + del ticket suma a bubbalo (no a popotes)');
    // el escáner con el código 12 sí agrega popotes
    await page.evaluate(() => { $('scanInput').focus(); $('scanInput').value = '12'; });
    await page.keyboard.press('Enter');
    await page.waitForTimeout(400);
    check((await qty17('300')) === 1, '17) escanear "12" agrega popotes (su código)');
    // f) se cobra y cada uno descuenta lo suyo
    await pay(page);
    await page.waitForFunction(() => !state.cart.length, null, { timeout: 8000 }).catch(() => {});
    check((await stock('COC-0001')) === 8 && (await stock('12')) === 8 && (await stock('300')) === 98 && (await stock('BEB-0001')) === 10,
      '17) se cobra y descuenta exacto (Coca 10→8, bubbalo 10→8, popotes 99→98, Agua intacta)',
      JSON.stringify([await stock('COC-0001'), await stock('12'), await stock('300'), await stock('BEB-0001')]));
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // 19) preticket: la caja manda lo que se está vendiendo para verlo en el panel, sin
    // tocar el inventario; al cobrar, la venta descuenta igual que siempre y el ticket queda vacío
    console.log('\n19) Preticket en el panel: ticket en curso, sin mover el inventario');
    await seed();
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    await openCash(page);
    const lastPre = () => page.evaluate(() => (window.__pre || []).slice(-1)[0] || null);
    await tapProduct(page, 'BEB-0001');
    await page.fill('#scanInput', '222');
    await page.press('#scanInput', 'Enter');
    await page.waitForTimeout(300);
    await page.click('#cartList [data-inc="BEB-0001"]');
    const gotTicket = await page.waitForFunction(() => {
      const t = (window.__pre || []).slice(-1)[0];
      return !!t && t.items.length === 2 && t.items.some((i) => i.sku === 'BEB-0001' && i.qty === 2);
    }, null, { timeout: 6000 }).then(() => true).catch(() => false);
    const pre1 = await lastPre();
    check(gotTicket, '19) la caja manda el ticket en curso (Agua x2, Refresco x1)', JSON.stringify(pre1));
    check(!!pre1 && pre1.items.some((i) => i.name === 'Refresco' && i.qty === 1 && i.price === 18), '19) cada renglón lleva nombre, cantidad y precio');
    check(!!pre1 && typeof pre1.cashier === 'string' && pre1.cashier.length > 0, '19) lleva quién está cobrando');
    check((await stock('BEB-0001')) === 10 && (await stock('P1759000000000ABC')) === 5, '19) mandar el preticket no mueve la existencia (Agua 10, Refresco 5)');
    const calls = await page.evaluate(() => (window.__pre || []).map((t) => JSON.stringify(t)));
    check(calls.every((c, i) => i === 0 || c !== calls[i - 1]), '19) solo manda cuando el ticket cambia', String(calls.length));
    await pay(page);
    try { await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }); ok('19) el cobro se completa'); } catch { bad('19) el cobro se completa'); }
    const emptied = await page.waitForFunction(() => {
      const t = (window.__pre || []).slice(-1)[0];
      return !!t && t.items.length === 0;
    }, null, { timeout: 6000 }).then(() => true).catch(() => false);
    check(emptied, '19) al cobrar, el panel recibe el ticket vacío');
    check((await stock('BEB-0001')) === 8, '19) inventario: Agua 10 -> 8 al cobrar', `(quedo ${await stock('BEB-0001')})`);
    check((await stock('P1759000000000ABC')) === 4, '19) inventario: Refresco 5 -> 4 al cobrar');
    check(errors.length === 0, '19) sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // 18) caja en el celular por Wi-Fi: la misma pantalla, abierta desde el navegador del
    // celular, habla con la PC por la red (servidor lan_route de la app, base en memoria).
    console.log('\n18) Celular en Wi-Fi');
    const LAN_PORT = process.env.TEST_LAN_PORT || '8766';
    const LAN = `http://127.0.0.1:${LAN_PORT}`;
    const lanServer = spawn('cargo', ['test', ...(process.env.CARGO_OFFLINE ? ['--offline'] : []), 'lan_bridge', '--', '--ignored', '--nocapture'], {
      cwd: path.join(root, 'src-tauri'),
      env: { ...process.env, TEST_LAN_PORT: LAN_PORT },
      stdio: 'ignore',
      shell: process.platform === 'win32',
    });
    try {
      const lanGet = async (p, body = {}) => (await fetch(LAN + p, { method: 'POST', body: JSON.stringify(body) })).json();
      for (let i = 0; i < 600; i++) {
        try { await lanGet('/__test/sales'); break; } catch { await new Promise((r) => setTimeout(r, 500)); }
      }
      const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
      await ctx.route((url) => !url.toString().startsWith(LAN), (route) => route.abort());
      const p = await ctx.newPage();
      const errs = [];
      p.on('pageerror', (e) => errs.push(String(e)));
      await p.goto(LAN + '/');
      check(await p.waitForSelector('#lanPairOverlay', { timeout: 10000 }).then(() => true).catch(() => false), '18) el celular pide el código de la PC antes de todo');
      await p.fill('#lanPairCode', '111111');
      await p.click('#lanPairOverlay button');
      check(await p.waitForFunction(() => (document.getElementById('lanPairMsg')?.textContent || '').includes('incorrecto'), null, { timeout: 5000 }).then(() => true).catch(() => false), '18) con un código malo no se enlaza');
      await p.fill('#lanPairCode', '246810');
      await p.click('#lanPairOverlay button');
      check(await p.waitForSelector('#lanPairOverlay', { state: 'detached', timeout: 8000 }).then(() => true).catch(() => false), '18) con el código de la PC se enlaza');
      await login(p);
      check(await p.evaluate(() => document.body.classList.contains('lan-mode')), '18) la pantalla sabe que está en el celular');
      await p.evaluate(() => { $('scanInput').focus(); $('scanInput').value = '111'; });
      await p.keyboard.press('Enter');
      await p.waitForTimeout(500);
      check((await p.locator('#cartList .cart-row').count()) === 1, '18) escanear el código agrega el producto en el celular');
      // v0.2.25: en el celular el encabezado es una fila delgada, la licencia es un punto y la barra de cobro queda fija abajo
      await p.evaluate(() => window.placeLicenseBadge && placeLicenseBadge());
      const mob = await p.evaluate(() => {
        const h = document.querySelector('header').getBoundingClientRect();
        const b = document.getElementById('licenseBadge');
        const foot = document.querySelector('#view-pos .cart-foot');
        const cb = document.getElementById('checkoutBtn').getBoundingClientRect();
        return { h: h.height, inHead: !!(b && b.closest('header') && b.classList.contains('lic-dot')), bw: b ? b.getBoundingClientRect().width : 0,
          fixed: getComputedStyle(foot).position === 'fixed', cbIn: cb.top >= 0 && cb.bottom <= innerHeight + 1, vh: innerHeight };
      });
      check(mob.h <= 80, '18) v0.2.25 el encabezado del celular es una sola fila delgada', String(mob.h));
      check(mob.inHead && mob.bw <= 20, '18) v0.2.25 la licencia es un punto dentro del encabezado (no tapa el contenido)', JSON.stringify(mob));
      check(mob.fixed && mob.cbIn, '18) v0.2.25 el total y "Cobrar" quedan fijos abajo, siempre a la vista', JSON.stringify(mob));
      await p.click('#checkoutBtn');
      await p.waitForSelector('#confirmPayBtn', { state: 'visible' });
      const co = await p.evaluate(() => {
        const t = document.getElementById('checkoutBigTotal').getBoundingClientRect();
        const r = document.getElementById('paymentAmountInput').getBoundingClientRect();
        const hb = document.querySelector('header').getBoundingClientRect().bottom;
        return { ok: t.top >= hb - 1 && r.bottom <= innerHeight + 1, t: t.top, r: r.bottom, hb };
      });
      check(co.ok, '18) v0.2.25 al abrir el cobro se ven "Total a pagar" y "Recibido" sin desplazarse', JSON.stringify(co));
      await p.click('#confirmPayBtn');
      await p.waitForFunction(() => !state.cart.length, null, { timeout: 8000 }).catch(() => {});
      await p.waitForTimeout(300);
      const ls = await p.evaluate(() => {
        const b = document.getElementById('lastSaleBox').getBoundingClientRect();
        const hb = document.querySelector('header').getBoundingClientRect().bottom;
        return { ok: !document.getElementById('lastSaleBox').classList.contains('hide') && b.top >= hb - 2 && b.top < innerHeight / 2, top: b.top, hb };
      });
      check(ls.ok, '18) v0.2.25 al cobrar se ve el recuadro verde con el cambio', JSON.stringify(ls));
      const sales = await lanGet('/__test/sales');
      check(sales.length === 1 && sales[0].terminal === 'Celular' && sales[0].notes === 'Venta desde celular', '18) la venta queda en la base de la PC marcada "Celular"', JSON.stringify(sales.map((s) => [s.terminal, s.notes])));
      const agua = await lanGet('/__test/item', { store: 'products', id: 'BEB-0001' });
      check(agua && agua.stock === 9, '18) descuenta la existencia de la PC (Agua 10→9)', String(agua && agua.stock));
      const r = await p.evaluate(async () => { try { await backend('save_product', { sku: 'X', name: 'X' }); return 'paso'; } catch (e) { return e.message; } });
      check(r.includes('se hace en la PC'), '18) guardar productos desde el celular se rechaza', r);
      await p.screenshot({ path: path.join(root, 'tests', 'celular-venta.png') }).catch(() => {});
      await p.reload();
      await p.waitForTimeout(1500);
      check((await p.locator('#lanPairOverlay').count()) === 0, '18) al recargar sigue enlazado');
      check(errs.length === 0, '18) sin errores de JavaScript', errs.join(' | '));
      await ctx.close();
    } finally {
      lanServer.kill();
    }
    // Reporte de DELFOS (v0.2.22): el inventario no cuadraba. El bote de basura borraba cualquier
    // movimiento (también el de una venta) y en "Sin existencia" se tecleaban entradas de más.
    console.log('\n20) Solo se borran entradas, salidas y mermas; una entrada grande desde la venta se confirma');
    await seed([product('BID-0181', '7501000000181', 'Bida mango 500', 15, 3), product('PAL-0001', '7501000000999', 'Paleta', 6, 0)]);
    const token18 = (await call('login', { code: '1234' })).sessionToken;
    const moves18 = async (sku) => (await call('history', { kind: 'moves', from: '2000-01-01T00:00:00Z', to: '' }, token18)).rows.filter((m) => m.sku === sku);
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await login(page);
    await openCash(page).catch(() => {});
    // a) se venden 2 Bida (3 -> 1)
    await scan('7501000000181');
    if (await page.locator('#lowStockDialog[open]').count()) await page.click('#lowStockOkBtn');
    await scan('7501000000181');
    if (await page.locator('#lowStockDialog[open]').count()) await page.click('#lowStockOkBtn'); // queda 1: aviso de inventario bajo
    await pay(page);
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    await page.waitForTimeout(600);
    check((await stock('BID-0181')) === 1, '20) la venta descuenta exacto (3 -> 1)', String(await stock('BID-0181')));
    // b) una entrada equivocada de 5 en Movimientos
    await call('movement', { sku: 'BID-0181', type: 'entrada_compra', quantity: 5 }, token18);
    await page.evaluate(async () => { dropRangeCache(); await loadData(); show('movements'); });
    await page.waitForSelector('#view-movements:not(.hide)');
    await page.waitForTimeout(400);
    const m18 = await moves18('BID-0181');
    const venta18 = m18.find((m) => m.type === 'venta');
    const entrada18 = m18.find((m) => m.type === 'entrada_compra');
    check(!!venta18 && (await page.locator(`#movesTable [data-delete-move="${venta18.id}"]`).count()) === 0, '20) la fila de la venta NO tiene bote de basura');
    check(!!entrada18 && (await page.locator(`#movesTable [data-delete-move="${entrada18.id}"]`).count()) === 1, '20) la fila de la entrada sí tiene bote de basura');
    // c) aunque alguien llame al borrado de la venta, se rechaza y nada cambia
    const r18 = await call('delete_movement', { id: venta18 ? venta18.id : 'x' }, token18);
    check(!!r18 && (r18.ok === false || r18.error) && (await stock('BID-0181')) === 6, '20) borrar el movimiento de una venta se rechaza y la existencia no se mueve (6)', JSON.stringify(r18).slice(0, 160));
    // d) borrar la entrada equivocada desde la pantalla regresa la existencia exacta (6 -> 1)
    await page.click(`#movesTable [data-delete-move="${entrada18.id}"]`);
    await page.waitForSelector('#confirmDialog[open]', { timeout: 4000 }).catch(() => {});
    await page.click('#acceptConfirmBtn');
    await page.waitForTimeout(900);
    check((await stock('BID-0181')) === 1, '20) borrar la entrada equivocada regresa la existencia (6 -> 1)', String(await stock('BID-0181')));
    const del18 = (await moves18('BID-0181')).filter((m) => m.type === 'eliminacion_movimiento');
    check(del18.length === 1 && (await page.locator(`#movesTable [data-delete-move="${del18[0].id}"]`).count()) === 0, '20) el registro "Movimiento eliminado" queda y no tiene bote de basura');
    // e) "Sin existencia": 35 cuando el ticket pide 1 se confirma; al cancelar no entra nada
    await page.evaluate(() => show('pos'));
    await scan('7501000000999');
    await page.waitForSelector('#noStockDialog[open]', { timeout: 4000 }).catch(() => {});
    await page.fill('#noStockQty', '35');
    await page.click('#noStockForm button[type="submit"]');
    await page.waitForSelector('#confirmDialog[open]', { timeout: 4000 }).catch(() => {});
    const c18 = await page.locator('#confirmMessage').innerText().catch(() => '');
    check(/Entrada de 35/.test(c18) && /solo necesita 1/.test(c18) && /de 0 a 35/.test(c18), '20) una entrada de 35 cuando falta 1 pide confirmar (0 → 35)', c18);
    await page.click('#cancelConfirmBtn');
    await page.waitForTimeout(400);
    check((await stock('PAL-0001')) === 0 && (await moves18('PAL-0001')).length === 0, '20) al cancelar no entra nada');
    check((await page.locator('#noStockDialog[open]').count()) > 0, '20) y regresa a "Sin existencia" para corregir la cantidad');
    // con la cantidad correcta (3) no pregunta de más, entra y se vende
    await page.fill('#noStockQty', '3');
    await page.click('#noStockForm button[type="submit"]');
    await page.waitForFunction(() => state.cart.some((l) => l.sku === 'PAL-0001'), null, { timeout: 6000 }).catch(() => {});
    check((await page.locator('#confirmDialog[open]').count()) === 0 && (await stock('PAL-0001')) === 3, '20) una entrada normal (3) no pide confirmar y suma exacto', String(await stock('PAL-0001')));
    await pay(page);
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    await page.waitForTimeout(600);
    check((await stock('PAL-0001')) === 2 && (await stock('BID-0181')) === 1, '20) se cobra y descuenta exacto (Paleta 3 -> 2, Bida intacta en 1)', JSON.stringify([await stock('PAL-0001'), await stock('BID-0181')]));
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();
    // v0.2.23: modo farmacia. Entrada con lote y caducidad desde la pantalla, venta que saca
    // primero lo que no tiene lote y luego el lote que caduca antes, sin vender lo caducado.
    console.log('\n21) Farmacia: lote y caducidad en la entrada, venta por caducidad y pantalla de Caducidades');
    await seed([product('MED-0001', '7501000000500', 'Amoxicilina 500', 80, 2)]);
    const token21 = (await call('login', { code: '1234' })).sessionToken;
    await call('pharmacy_set', { enabled: true }, token21);
    await call('save_catalog', { kind: 'category', name: 'Bebidas' }, token21);
    const lots21 = async () => ((await call('data', {}, token21)).lots || []).filter((l) => l.sku === 'MED-0001');
    const lotQty21 = async (code) => (await lots21()).filter((l) => l.lot === code).reduce((a, l) => a + l.qty, 0);
    const dayOff = (n) => { const d = new Date(); d.setDate(d.getDate() + n); const p = (x) => String(x).padStart(2, '0'); return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`; };
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await login(page);
    await openCash(page).catch(() => {});
    await page.evaluate(async () => { await loadData(); show('movements'); setMoveType('entrada_compra'); });
    await page.waitForSelector('#view-movements:not(.hide)');
    check(await page.locator('#moveLot').isVisible() && await page.locator('#moveExpiry').isVisible(), '21) con modo farmacia, la entrada pide lote y caducidad');
    await page.fill('#moveScan', await page.evaluate(() => state.products.find((p) => p.sku === 'MED-0001')?.barcode || 'MED-0001'));
    await page.press('#moveScan', 'Enter');
    await page.waitForFunction(() => document.getElementById('moveSku').value === 'MED-0001', null, { timeout: 4000 });
    // v0.2.27: un producto que aún no dice si lleva caducidad pregunta primero (una sola vez)
    check(await page.locator('#moveExpiryAsk').isVisible(), '21) v0.2.27 la primera entrada pregunta "¿lleva caducidad?"');
    await page.fill('#moveQty', '3');
    await page.click('[data-move-exp="si"]');
    await page.click('#movementForm button.green:not([data-move])');
    await page.waitForTimeout(400);
    check((await stock('MED-0001')) === 2, '21) v0.2.27 con "Sí" y sin lote ni caducidad no se guarda la entrada');
    await page.fill('#moveLot', 'a1');
    await page.fill('#moveExpiry', dayOff(120));
    await page.click('#movementForm button.green:not([data-move])');
    await page.waitForTimeout(900);
    check((await stock('MED-0001')) === 5 && (await lotQty21('A1')) === 3, '21) la entrada suma a la existencia (2 -> 5) y crea el lote A1 con 3', JSON.stringify([await stock('MED-0001'), await lots21()]));
    // un lote que ya caducó (llegó así o se quedó en el anaquel)
    await call('movement', { sku: 'MED-0001', type: 'entrada_compra', quantity: 1, lot: 'VIEJO', expiry: dayOff(-2), reason: 'Compra' }, token21);
    await page.evaluate(async () => { await loadData(); show('pos'); });
    // se venden 3: salen las 2 sin lote y 1 del lote A1; el caducado no se toca
    for (let i = 0; i < 3; i++) {
      await scan('7501000000500');
      if (await page.locator('#lowStockDialog[open]').count()) await page.click('#lowStockOkBtn');
    }
    await pay(page);
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    await page.waitForTimeout(700);
    check((await stock('MED-0001')) === 3, '21) la venta descuenta exacto (6 -> 3)', String(await stock('MED-0001')));
    check((await lotQty21('A1')) === 2 && (await lotQty21('VIEJO')) === 1, '21) salió primero lo sin lote, luego A1; el lote caducado no se vendió', JSON.stringify(await lots21()));
    await page.evaluate(async () => { await loadData(); show('expiry'); });
    await page.waitForSelector('#view-expiry:not(.hide)');
    const t21 = await page.locator('#expiryTable').innerText().catch(() => '');
    check(/VIEJO/.test(t21) && /Caduc/.test(t21), '21) Caducidades muestra el lote caducado', t21.slice(0, 200));
    check(errors.length === 0, '21) sin errores de JavaScript', errors.join(' | '));
    await context.close();

    console.log('\n22) Diseño C: productos a la vista en la venta, sin ventana aparte');
    {
      const many = [];
      for (let i = 1; i <= 130; i++) many.push({ ...product(`MAS-${String(i).padStart(3, '0')}`, `75099${String(i).padStart(8, '0')}`, `Producto ${String(i).padStart(3, '0')}`, 10, 5), category: 'Abarrotes' });
      await seed(many);
      const t22 = (await call('login', { code: '1234' })).sessionToken;
      // una caja que guardó los colores de antes tal cual: se ve el diseño nuevo; uno personalizado se respeta
      await call('save_settings', { accent: '#125f56', accent2: '#cf7f2a', danger: '#aa0000' }, t22);
      const before22 = await call('data', {}, t22);
      ({ page, errors, context } = await newPage(browser));
      await login(page);
      await openCash(page).catch(() => {});
      await page.waitForTimeout(400);
      const css22 = await page.evaluate(() => ['--accent', '--danger'].map((v) => document.documentElement.style.getPropertyValue(v).trim().toLowerCase()));
      check(css22[0] === '#2563eb', '22) el color de antes guardado tal cual se muestra con el azul nuevo', css22[0]);
      check(css22[1] === '#aa0000', '22) un color personalizado se respeta', css22[1]);
      check((await page.locator('#productDialog').count()) === 0, '22) ya no existe la ventana de productos');
      check((await page.locator('#categoryGrid [data-cat=""]').count()) === 1, '22) hay pestaña "Todos"');
      const visible22 = await page.locator('#productGrid [data-add]').count();
      check(visible22 === 120 && (await page.locator('#productGrid [data-grid-more]').count()) === 1, '22) "Todos" muestra 120 productos y el botón "Mostrar más"', String(visible22));
      await page.click('#productGrid [data-grid-more]');
      check((await page.locator('#productGrid [data-add]').count()) === 133, '22) "Mostrar más" enseña el resto (133)');
      await page.click('[data-cat="Bebidas"]');
      check((await page.locator('#productGrid [data-add]').count()) === 3, '22) la pestaña Bebidas filtra (Agua, Refresco y Granel)');
      await page.click('#productGrid [data-add="BEB-0001"]');
      await page.click('#productGrid [data-add="BEB-0001"]');
      check((await cartRows(page)) === 1 && /2/.test(await page.locator('#cartList .cart-row').first().innerText()), '22) tocar dos veces la tarjeta suma 2 piezas al ticket');
      check(/8 pz/.test(await page.locator('#productGrid [data-add="BEB-0001"]').innerText()), '22) la tarjeta muestra la existencia que queda (10 - 2 = 8)');
      check(/2 artículos/.test(await page.locator('#cartCount').innerText()), '22) el ticket dice cuántos artículos lleva');
      await page.fill('#saleSearchInput', 'refresco');
      await page.dispatchEvent('#saleSearchInput', 'input');
      await page.waitForTimeout(300);
      check(await page.locator('#saleSearchResults [data-add="P1759000000000ABC"]').isVisible() && !(await page.locator('#productGrid').isVisible()), '22) al buscar se ven los resultados en lugar de la cuadrícula');
      await page.fill('#saleSearchInput', '');
      await page.dispatchEvent('#saleSearchInput', 'input');
      await pay(page);
      await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
      await page.waitForTimeout(500);
      check((await stock('BEB-0001')) === 8 && (await stock('P1759000000000ABC')) === 5 && (await stock('MAS-001')) === 5, '22) el cobro descuenta exacto (Agua 10 -> 8) y lo demás queda igual');
      const after22 = await call('data', {}, t22);
      const same22 = before22.products.every((p) => { const q = after22.products.find((x) => x.sku === p.sku); return q && q.name === p.name && q.barcode === p.barcode && (p.sku === 'BEB-0001' || q.stock === p.stock); });
      check(same22 && after22.products.length === before22.products.length, '22) nombres, códigos y existencias de lo que ya había quedan intactos');
      check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
      await context.close();
    }

    // v0.2.24 (fase 1 del cobro): un solo paso, billetes, cambio a la vista, sin ventana "Venta cerrada"
    // y sin recargar todo después de cobrar. El descuento del inventario no cambia.
    console.log('\n23) Cobro en un paso: Enter cobra, billetes, cambio a la vista y sin recargar');
    await seed();
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await login(page);
    await openCash(page);
    const t23 = (await call('login', { code: '1234' })).sessionToken;
    const before23 = await call('data', {}, t23);
    await page.evaluate(() => {
      window.__ops = []; window.__opens = 0;
      const br = window.__bridge;
      window.__bridge = (op, payload, token) => { window.__ops.push(op); return br(op, payload, token); };
      const o = window.open; window.open = (...a) => { window.__opens++; return o(...a); };
      // una caja que guardó "mostrar el ticket en pantalla" (lo de antes) ya no ve la ventana
      state.settings.ticketShowReceiptDialog = true; state.settings.closedSaleDialog = false; state.settings.ticketAutoPrint = false;
    });
    const screenMatchesDb = async (skus) => {
      const d = await call('data', {}, t23);
      return page.evaluate(([db, ks]) => ks.every((k) => { const a = state.products.find((p) => p.sku === k), b = db.find((p) => p.sku === k); return a && b && Number(a.stock) === Number(b.stock); }), [d.products, skus]);
    };
    // a) efectivo: escribir lo recibido y Enter
    await tapProduct(page, 'BEB-0001');
    await tapProduct(page, 'P1759000000000ABC'); // 12.50 + 18 = 30.50
    await page.keyboard.press('F9');
    await page.waitForSelector('#view-checkout:not(.hide)');
    await page.waitForTimeout(150);
    check(await page.evaluate(() => document.activeElement?.id === 'paymentAmountInput'), '23) F9 abre el cobro con el cursor en "Recibido"');
    const bills = await page.locator('#quickBills [data-bill]').allInnerTexts();
    check(JSON.stringify(bills) === JSON.stringify(['Exacto', '$50', '$100', '$200', '$500']), '23) billetes: Exacto y solo los que alcanzan ($20 no sale con $30.50)', JSON.stringify(bills));
    check(await page.locator('#autoFillPaymentBtn').isHidden() && await page.locator('#addPaymentBtn').isHidden(), '23) "Auto" y "Agregar pago" ya no están en el camino normal');
    await page.keyboard.type('50');
    check(/Cambio/.test(await page.locator('#checkoutChangeBox').innerText()) && /19\.50/.test(await page.locator('#checkoutChangeText').innerText()), '23) el cambio se ve mientras se escribe ($19.50)');
    await page.evaluate(() => { window.__ops = []; });
    const t23a = Date.now();
    await page.keyboard.press('Enter');
    const done23a = await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).then(() => true).catch(() => false);
    check(done23a, `23) Enter cobra y regresa a la venta (${Date.now() - t23a} ms)`);
    check(await page.evaluate(() => !document.getElementById('receiptDialog').open && state.view === 'pos'), '23) no sale la ventana "Venta cerrada" (aunque la caja tuviera guardada la opción vieja)');
    check(/19\.50/.test(await page.locator('#lastSaleChange').innerText()), '23) el cambio queda grande en el ticket ($19.50)');
    check((await stock('BEB-0001')) === 9 && (await stock('P1759000000000ABC')) === 4, '23) la base descuenta exacto (Agua 10 -> 9, Refresco 5 -> 4)');
    check(await screenMatchesDb(['BEB-0001', 'P1759000000000ABC', 'GRA-0001']), '23) la pantalla muestra la misma existencia que la base, sin recargar');
    const ops23 = await page.evaluate(() => window.__ops.slice());
    check(ops23.includes('checkout') && !ops23.includes('data'), '23) después de cobrar ya no se vuelve a cargar todo', JSON.stringify(ops23));
    // b) lo recibido no alcanza: no cobra
    await tapProduct(page, 'BEB-0001');
    check(await page.locator('#lastSaleBox').isHidden(), '23) al agregar el siguiente producto se quita el recuadro de la venta anterior');
    await page.keyboard.press('F9');
    await page.waitForSelector('#view-checkout:not(.hide)');
    await page.waitForTimeout(150);
    await page.keyboard.type('10');
    await page.keyboard.press('Enter');
    try { await toastHas(page, 'Faltan'); ok('23) si lo recibido no alcanza avisa "Faltan" y no cobra'); } catch { bad('23) si lo recibido no alcanza avisa "Faltan" y no cobra'); }
    check((await stock('BEB-0001')) === 9 && await page.evaluate(() => state.view === 'checkout' && state.cart.length === 1), '23) no se movió la existencia y el ticket sigue igual');
    // c) vacío + Enter = exacto
    await page.fill('#paymentAmountInput', '');
    await page.keyboard.press('Enter');
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    check((await stock('BEB-0001')) === 8 && /\$0\.00/.test(await page.locator('#lastSaleChange').innerText()), '23) "Recibido" vacío + Enter cobra exacto (cambio $0.00)');
    // d) un billete cobra de una vez
    await tapProduct(page, 'GRA-0001'); // 9.00
    await page.keyboard.press('F9');
    await page.waitForSelector('#quickBills [data-bill="20"]');
    await page.click('#quickBills [data-bill="20"]');
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    check((await stock('GRA-0001')) === 6 && /11\.00/.test(await page.locator('#lastSaleChange').innerText()), '23) el botón $20 cobra de una vez (cambio $11.00)');
    // e) tarjeta: Enter cobra el total
    await tapProduct(page, 'P1759000000000ABC');
    await page.keyboard.press('F9');
    await page.waitForSelector('#view-checkout:not(.hide)');
    await page.click('#paymentMethodPicker [data-method="Tarjeta"]');
    check(await page.locator('#payAmountRow').isHidden() && /18\.00/.test(await page.locator('#nonCashNote').innerText()), '23) con tarjeta no se teclea monto: se cobra el total');
    await page.keyboard.press('Enter');
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    const sales23 = (await call('data', {}, t23)).sales;
    const card23 = sales23.find((x) => x.paymentMethod === 'Tarjeta');
    check((await stock('P1759000000000ABC')) === 3 && !!card23 && Number((card23.paymentBreakdown || {}).Tarjeta) === 18, '23) tarjeta: venta con el total exacto y existencia 4 -> 3');
    // f) dividir pago: tarjeta + efectivo con cambio
    await tapProduct(page, 'BEB-0001');
    await tapProduct(page, 'BEB-0001'); // 25.00
    await page.keyboard.press('F9');
    await page.waitForSelector('#view-checkout:not(.hide)');
    await page.click('#splitPayBtn');
    check(await page.locator('#splitSummary').isVisible() && await page.locator('#addPaymentBtn').isVisible(), '23) "Dividir pago" muestra el cobro con varias formas');
    await page.click('#paymentMethodPicker [data-method="Tarjeta"]');
    await page.fill('#paymentAmountInput', '10');
    await page.click('#addPaymentBtn');
    await page.click('#paymentMethodPicker [data-method="Efectivo"]');
    await page.fill('#paymentAmountInput', '20');
    await page.press('#paymentAmountInput', 'Enter');
    await page.keyboard.press('F9');
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    const split23 = (await call('data', {}, t23)).sales.find((x) => x.paymentMethod === 'Mixto');
    check((await stock('BEB-0001')) === 6 && !!split23 && Number(split23.paymentBreakdown.Tarjeta) === 10 && Number(split23.paymentBreakdown.Efectivo) === 15, '23) dividir pago: Tarjeta $10 + Efectivo $15, Agua 8 -> 6', JSON.stringify(split23 && split23.paymentBreakdown));
    check(/5\.00/.test(await page.locator('#lastSaleChange').innerText()), '23) dividir pago: el cambio del efectivo ($5.00) queda a la vista');
    // g) imprimir desde el recuadro
    await page.click('#lastSalePrintBtn');
    check(await page.evaluate(() => window.__opens >= 1), '23) "Imprimir ticket" imprime la venta recién cobrada');
    // h) Esc regresa a la venta sin perder el ticket
    await tapProduct(page, 'BEB-0001');
    await page.keyboard.press('F9');
    await page.waitForSelector('#view-checkout:not(.hide)');
    await page.keyboard.press('Escape');
    check(await page.evaluate(() => state.view === 'pos' && state.cart.length === 1), '23) Esc regresa a la venta con el ticket intacto');
    // i) quien quiera la ventana "Venta cerrada" la puede prender (se guarda)
    const saved23 = await call('save_settings', { ...before23.settings, closedSaleDialog: true }, t23);
    check(saved23.settings && saved23.settings.closedSaleDialog === true, '23) la opción "Mostrar la ventana Venta cerrada" se guarda');
    await page.evaluate(() => { state.settings.closedSaleDialog = true; });
    await pay(page);
    check(await page.waitForSelector('#receiptDialog[open]', { timeout: 8000 }).then(() => true).catch(() => false), '23) con la opción prendida sí sale la ventana');
    await page.evaluate(() => { document.querySelectorAll('dialog[open]').forEach((d) => d.close()); state.settings.closedSaleDialog = false; show('pos'); });
    await call('save_settings', { ...before23.settings, closedSaleDialog: false }, t23);
    check((await stock('BEB-0001')) === 5, '23) esa venta también descuenta exacto (6 -> 5)');
    // j) farmacia: la pantalla queda con los mismos lotes que la base
    await call('pharmacy_set', { enabled: true }, t23);
    await call('movement', { type: 'entrada_compra', sku: 'GRA-0001', quantity: 4, lot: 'L23', expiry: new Date(Date.now() + 90 * 864e5).toISOString().slice(0, 10), reason: 'Compra' }, t23);
    await page.evaluate(() => loadData());
    await tapProduct(page, 'GRA-0001');
    await page.keyboard.press('F9');
    await page.waitForSelector('#view-checkout:not(.hide)');
    await page.waitForTimeout(150);
    await page.evaluate(() => { const l = state.cart.find((x) => x.sku === 'GRA-0001'); if (l) l.qty = 8; renderCart(); updatePaymentAmountUi(); updateCheckoutTotals(); });
    await page.keyboard.press('Enter');
    await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 8000 }).catch(() => {});
    const d23 = await call('data', {}, t23);
    const lotDb = (d23.lots || []).filter((l) => l.sku === 'GRA-0001').map((l) => [l.lot || l.code || l.id, Number(l.qty)]);
    const lotScreen = await page.evaluate(() => (state.lots || []).filter((l) => l.sku === 'GRA-0001').map((l) => [l.lot || l.code || l.id, Number(l.qty)]));
    check((await stock('GRA-0001')) === 2 && JSON.stringify(lotDb) === JSON.stringify(lotScreen) && lotDb.length === 1 && lotDb[0][1] === 2, '23) farmacia: sale primero lo sin lote y la pantalla tiene los mismos lotes que la base', JSON.stringify([lotDb, lotScreen]));
    // k) lo que ya había queda intacto (solo bajó lo vendido)
    const after23 = await call('data', {}, t23);
    const same23 = before23.products.every((p) => { const q = after23.products.find((x) => x.sku === p.sku); return q && q.name === p.name && q.barcode === p.barcode && Number(q.price) === Number(p.price); });
    check(same23 && after23.products.length === before23.products.length, '23) nombres, códigos y precios de lo que ya había quedan intactos');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // Rapidez del cobro con volumen tipo DELFOS (500 productos y 7,000 ventas)
    console.log('\n23b) Rapidez: cobrar con 500 productos y 7,000 ventas');
    await call('__test_reset');
    for (let i = 0; i < 500; i++) await call('__test_put_product', product('V' + (1000 + i), String(7500000000000 + i), 'Producto ' + i, 10, 50));
    await call('__test_bulk_sales', { n: 7000 });
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await login(page);
    await openCash(page).catch(() => {});
    const times23 = [];
    for (let i = 0; i < 3; i++) {
      await page.keyboard.type(String(7500000000003 + i)); await page.keyboard.press('Enter');
      await page.waitForFunction(() => state.cart.length === 1, null, { timeout: 8000 });
      await page.keyboard.press('F9');
      await page.waitForSelector('#view-checkout:not(.hide)');
      await page.waitForTimeout(100);
      const t = Date.now();
      await page.keyboard.press('Enter');
      await page.waitForSelector('#lastSaleBox:not(.hide)', { timeout: 15000 });
      await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
      times23.push(Date.now() - t);
    }
    check(Math.max(...times23) < 600, `23b) de Enter a poder escanear otra vez: ${JSON.stringify(times23)} ms`);
    check((await stock('V1003')) === 49 && (await stock('V1004')) === 49 && (await stock('V1005')) === 49, '23b) cada venta descontó exacto (50 -> 49)');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // v0.2.24: rediseño de pantallas. Solo cambia cómo se ve y cómo se llega; las reglas del inventario no cambian.
    console.log('\n24) Rediseño: Inicio, Configuración, Productos, Entradas y salidas, Conteo, Kardex y Corte');
    await seed([
      { ...product('BAJ-0001', '333', 'Papas baja', 15, 1), minStock: 2 },
      { ...product('CER-0001', '444', 'Chicle sin', 5, 0), minStock: 1 },
    ]);
    const boss24 = await call('login', { code: '1234' });
    await call('save_user', { username: '2001', password: '2001', displayName: 'Ana', role: 'cajero' }, boss24.sessionToken);
    await call('open_cash_register', { openingAmount: 100 }, boss24.sessionToken);
    await call('checkout', { clientId: 'S24-A', items: [{ sku: 'BEB-0001', qty: 2 }], payments: { Efectivo: 25 } }, boss24.sessionToken);
    const s24b = await call('checkout', { clientId: 'S24-B', items: [{ sku: 'P1759000000000ABC', qty: 1 }], payments: { Efectivo: 18 } }, boss24.sessionToken);
    const s24bId = (s24b.sale && s24b.sale.id) || s24b.id || 'S24-B';
    await call('cancel_sale', { id: s24bId }, boss24.sessionToken);
    const snap24 = async () => Object.fromEntries((await dataNow()).products.map((p) => [p.sku, [p.name, p.barcode, p.stock]]));
    const before24 = await snap24();
    ({ page, errors, context } = await newPage(browser));
    await page.evaluate(fakePrint);
    await page.fill('#authCode', '1234');
    await page.press('#authCode', 'Enter');
    await page.waitForFunction(() => !document.body.classList.contains('locked'), null, { timeout: 8000 });
    // v0.2.28: al entrar se ve Venta; Venta va primero en el menú y el ticket queda a la izquierda
    check(await page.evaluate(() => state.view === 'pos'), '24) v0.2.28 al entrar se ve Venta');
    {
      const lay = await page.evaluate(() => ({ nav: [...document.querySelectorAll('#nav button')].map((b) => b.dataset.view), cart: document.querySelector('#view-pos .cart').getBoundingClientRect().left, prod: document.querySelector('#view-pos .sale-panel').getBoundingClientRect().left, scan: document.activeElement && document.activeElement.id }));
      check(lay.nav[0] === 'pos' && lay.nav[1] === 'home', '24) v0.2.28 en el menú lateral va primero Venta y luego Inicio', JSON.stringify(lay.nav));
      check(lay.cart < lay.prod, '24) v0.2.28 en la PC el ticket queda a la izquierda y los productos a la derecha', JSON.stringify(lay));
    }
    await page.evaluate(() => navTo('home'));
    {
      // v0.2.25: en la PC nada cambia: menú lateral, licencia en la esquina y el total dentro del ticket
      const pc = await page.evaluate(() => { window.placeLicenseBadge && placeLicenseBadge(); const b = document.getElementById('licenseBadge'); return { w: document.querySelector('header').getBoundingClientRect().width, body: !b || b.parentNode === document.body, foot: getComputedStyle(document.querySelector('#view-pos .cart-foot')).position }; });
      check(pc.w <= 100 && pc.body && pc.foot !== 'fixed', '24) v0.2.25 la vista de PC queda igual (menú lateral, licencia en la esquina, total dentro del ticket)', JSON.stringify(pc));
    }
    await page.waitForSelector('#homeSoldToday', { timeout: 4000 });
    const sold24 = await page.locator('#homeSoldToday').innerText();
    check(/\$25\.00/.test(sold24), '24) Inicio: "Vendido hoy" no suma la venta cancelada ($25.00)', sold24);
    check(/\$125\.00/.test(await page.locator('#homeCash').innerText()), '24) Inicio: efectivo en caja = fondo $100 + $25', await page.locator('#homeCash').innerText());
    check(/Utilidad/.test(await page.locator('#homeBox').innerText()), '24) Inicio: el administrador ve la utilidad');
    check((await page.locator('#homeLowCount').innerText()).includes('2'), '24) Inicio: "Por acabarse" cuenta los 2 productos bajos', await page.locator('#homeLowCount').innerText());
    // Configuración: grupos y buscador
    await page.evaluate(() => show('design'));
    check((await page.locator('#view-design .hub-tile').count()) > 8, '24) Configuración muestra los accesos por grupos');
    await page.fill('#hubSearch', 'kardex');
    await page.dispatchEvent('#hubSearch', 'input');
    check((await page.locator('#view-design .hub-tile:not(.hub-off):not(.hide)').count()) === 1, '24) el buscador de Configuración deja solo "Kardex"');
    await page.fill('#hubSearch', 'zzzz');
    await page.dispatchEvent('#hubSearch', 'input');
    check(await page.locator('#hubEmpty').isVisible(), '24) si no encuentra nada lo dice');
    await page.fill('#hubSearch', '');
    await page.dispatchEvent('#hubSearch', 'input');
    // Productos: filtros
    await page.evaluate(() => show('products'));
    await page.click('[data-pfilter="out"]');
    let pt24 = await page.locator('#productsTable').innerText();
    check(/Chicle sin/.test(pt24) && !/Agua/.test(pt24), '24) Productos: "Sin existencia" filtra bien');
    await page.click('[data-pfilter="low"]');
    pt24 = await page.locator('#productsTable').innerText();
    check(/Papas baja/.test(pt24) && /Chicle sin/.test(pt24) && !/Agua/.test(pt24), '24) Productos: "Por acabarse" filtra bien');
    await page.click('[data-pfilter="all"]');
    // Kardex desde Productos y rangos rápidos
    await page.click('[data-kardex="BEB-0001"]');
    await page.waitForFunction(() => state.view === 'kardex' && document.querySelectorAll('#kardexTable tbody tr').length > 0, null, { timeout: 6000 }).catch(() => {});
    check(/Venta/.test(await page.locator('#kardexTable').innerText().catch(() => '')), '24) "Ver kardex" desde Productos abre el kardex de ese producto');
    await page.click('[data-krange="today"]');
    await page.waitForTimeout(600);
    check(/Venta/.test(await page.locator('#kardexTable').innerText()), '24) Kardex: "Hoy" muestra la venta de hoy');
    check(/Agua/.test(await page.locator('#kardexSummary').innerText()), '24) Kardex: el resumen dice de qué producto es');
    // Entradas y salidas: escanear (con ceros), vista previa, Enter guarda y regresa al escáner
    await page.evaluate(() => { show('movements'); setMoveType('entrada_compra'); });
    await page.fill('#moveScan', '0333');
    await page.press('#moveScan', 'Enter');
    await page.waitForFunction(() => document.getElementById('moveSku').value === 'BAJ-0001', null, { timeout: 4000 }).catch(() => {});
    check(await page.evaluate(() => document.getElementById('moveSku').value === 'BAJ-0001'), '24) Entradas: el código con ceros (0333) encuentra el producto');
    await page.fill('#moveQty', '4');
    await page.dispatchEvent('#moveQty', 'input');
    check(/de 1 a 5/.test(await page.locator('#movePreview').innerText()), '24) Entradas: dice "La existencia pasa de 1 a 5"');
    await page.press('#moveQty', 'Enter');
    await page.waitForFunction(() => /Papas baja/.test(document.getElementById('moveResult')?.textContent || ''), null, { timeout: 6000 }).catch(() => {});
    check((await stock('BAJ-0001')) === 5, '24) Entradas: Enter guarda la entrada (1 -> 5)');
    check(await page.evaluate(() => document.activeElement?.id === 'moveScan' && !document.getElementById('moveSku').value), '24) Entradas: después de guardar el cursor vuelve al escáner');
    await page.evaluate(() => setMoveType('salida_manual'));
    await page.click('[data-reason="Consumo interno"]');
    check((await page.locator('#moveReason').inputValue()) === 'Consumo interno', '24) Salidas: los motivos rápidos llenan el motivo');
    // Conteo: solo cambian los productos contados; se puede pausar
    await page.evaluate(() => { localStorage.removeItem('tp_count_draft_v1'); state.countDraft = undefined; show('counts'); });
    await page.click('#startInventoryBtn');
    for (const [code, n] of [['111', 7], ['0222', 5]]) {
      await page.fill('#countScan', code);
      await page.press('#countScan', 'Enter');
      await page.waitForTimeout(150);
      await page.keyboard.type(String(n));
      await page.keyboard.press('Enter');
    }
    check(/^2 de/.test((await page.locator('#countProgress').innerText()).trim()), '24) Conteo: escanear y escribir avanza el conteo (2 de …)', await page.locator('#countProgress').innerText());
    check(/1 cuadran/.test(await page.locator('#countProgress').innerText()) && /1 faltan/.test(await page.locator('#countProgress').innerText()), '24) Conteo: marca lo que cuadra y lo que falta');
    await page.click('#pauseCountBtn');
    await page.waitForTimeout(300);
    check((await stock('BEB-0001')) === 8, '24) Conteo: pausar no cambia la existencia');
    await page.evaluate(() => { state.countDraft = undefined; show('counts'); });
    check(/^2 de/.test((await page.locator('#countProgress').innerText()).trim()), '24) Conteo: al volver sigue donde se quedó');
    await page.click('#saveInventoryBtn');
    await page.waitForSelector('#confirmDialog[open]', { timeout: 4000 }).catch(() => {});
    const conf24 = await page.locator('#confirmMessage').innerText().catch(() => '');
    check(/Contaste 2 de/.test(conf24) && /sin contar no cambian/.test(conf24), '24) Conteo: antes de aplicar muestra el resumen', conf24);
    await page.click('#acceptConfirmBtn');
    await page.waitForFunction(() => state.view === 'count-history', null, { timeout: 8000 }).catch(() => {});
    const after24 = await snap24();
    check(after24['BEB-0001'][2] === 7 && after24['P1759000000000ABC'][2] === 5, '24) Conteo: se ajustan solo los contados (Agua 8 -> 7, Refresco queda en 5)');
    check(after24['BAJ-0001'][2] === 5 && after24['GRA-0001'][2] === before24['GRA-0001'][2] && after24['CER-0001'][2] === 0, '24) Conteo: los no contados quedan igual');
    check(Object.keys(before24).every((k) => after24[k] && after24[k][0] === before24[k][0] && after24[k][1] === before24[k][1]), '24) nombres y códigos de todos los productos quedan intactos');
    // Corte: efectivo esperado grande, sin la venta cancelada
    await page.evaluate(() => show('cashcut'));
    check((await page.locator('#cutCashExpected').innerText()).includes('$125.00'), '24) Corte: "Efectivo que debe haber" = $125.00 (sin la venta cancelada)', await page.locator('#cutCashExpected').innerText());
    const met24 = await page.locator('#cashCutMetrics').innerText();
    check(/\$25\.00/.test(met24) && /Canceladas\s*1/i.test(met24.replace(/\n/g, ' ')), '24) Corte: Vendido $25.00 y 1 cancelada aparte', met24.replace(/\s+/g, ' '));
    check(/Utilidad/i.test(met24), '24) Corte: el administrador ve la utilidad');
    check(/Agua/.test(await page.locator('#cashCutDetail').innerText()) && /111/.test(await page.locator('#cashCutDetail').innerText()), '24) Corte: productos vendidos con nombre y código');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();
    // Cajero: Inicio sin utilidad; escanear en Inicio lleva a Venta con el producto
    ({ page, errors, context } = await newPage(browser));
    await page.fill('#authCode', '2001');
    await page.press('#authCode', 'Enter');
    await page.waitForFunction(() => !document.body.classList.contains('locked'), null, { timeout: 8000 });
    check(await page.evaluate(() => state.view === 'pos'), '24) v0.2.28 el cajero también entra directo a Venta');
    await page.evaluate(() => navTo('home'));
    await page.waitForSelector('#homeSoldToday', { timeout: 4000 });
    check(!/Utilidad/.test(await page.locator('#homeBox').innerText()), '24) Inicio: el cajero NO ve la utilidad');
    await page.evaluate(() => show('cashcut'));
    check(!/Utilidad/i.test(await page.locator('#cashCutMetrics').innerText()), '24) Corte: el cajero NO ve la utilidad');
    await page.evaluate(() => show('home'));
    await page.waitForTimeout(200);
    await page.keyboard.type('111');
    await page.keyboard.press('Enter');
    await page.waitForFunction(() => state.view === 'pos' && state.cart.some((l) => l.sku === 'BEB-0001'), null, { timeout: 4000 }).catch(() => {});
    check(await page.evaluate(() => state.view === 'pos' && state.cart.some((l) => l.sku === 'BEB-0001')), '24) escanear en Inicio lleva a Venta con el producto en el ticket');
    check((await stock('BEB-0001')) === 7, '24) escanear no descuenta hasta cobrar');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // 25) v0.2.26: acceso, temas, casilla de farmacia por licencia y pantallas rediseñadas (solo pantalla)
    await call('__test_reset', {});
    await seed();
    const before25 = {};
    for (const sku of ['BEB-0001', 'P1759000000000ABC', 'GRA-0001']) { const p = await call('__test_get_product', { sku }); before25[sku] = [p.name, p.barcode, p.stock]; }
    ({ page, errors, context } = await newPage(browser));
    check(await page.locator('#authExitBtn').isVisible() && !(await page.locator('#authExitBtn').evaluate((b) => b.classList.contains('danger'))), '25) acceso: "Cerrar la aplicación" es un enlace discreto, no un botón rojo');
    await page.click('[data-key="1"]'); await page.click('[data-key="2"]'); await page.click('[data-key="back"]');
    check((await page.locator('#authCode').inputValue()) === '1', '25) acceso: ⌫ borra solo el último número');
    await page.click('[data-key="clear"]');
    check((await page.locator('#authCode').inputValue()) === '', '25) acceso: C limpia todo');
    await login(page);
    await openCash(page);
    await page.evaluate(() => show('design'));
    check((await page.locator('#view-design #logoutBtn').count()) === 0, '25) Configuración ya no tiene un segundo "Salir"');
    // tema: sin licencia de farmacia la caja queda con Tienda
    check(await page.evaluate(() => themeOf({ ...DEFAULT_SETTINGS, ...state.settings }) === 'tienda'), '25) sin farmacia en la licencia, el tema es Tienda');
    await page.evaluate(() => show('personalization'));
    await page.click('[data-design-tab="colors"]');
    await page.click('#themePicker [data-theme="cafeteria"]');
    check(/\$128\.50/.test(await page.locator('#themePreview').innerText()), '25) Apariencia: la vista previa se dibuja');
    await page.click('#designForm button[type="submit"]').catch(() => page.evaluate(() => document.getElementById('designForm').requestSubmit()));
    await page.waitForTimeout(500);
    const set25 = await page.evaluate(async () => (await backend('data', {})).settings || {});
    check(set25.theme === 'cafeteria' && set25.accent === '#9a3412', '25) elegir Cafetería guarda el tema y sus colores', JSON.stringify({ t: set25.theme, a: set25.accent }));
    check(await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--accent').trim().toLowerCase() === '#9a3412'), '25) el tema se aplica en toda la caja');
    // Ventas: buscar, filtros y detalle del ticket
    await page.evaluate(() => show('pos'));
    await page.keyboard.type('111'); await page.keyboard.press('Enter');
    await page.waitForFunction(() => state.cart.length > 0, null, { timeout: 4000 });
    await pay(page);
    await page.waitForTimeout(600);
    await page.evaluate(() => show('sales'));
    await page.click('[data-squick="0"]');
    await page.waitForTimeout(300);
    check(/Tickets\s*1/.test((await page.locator('#salesSummary').innerText()).replace(/\n/g, ' ')), '25) Ventas: "Hoy" muestra 1 ticket', await page.locator('#salesSummary').innerText());
    await page.click('[data-sale-row]');
    check(/Agua/.test(await page.locator('#saleDetail').innerText()) && (await page.locator('#saleDetail [data-sd-print]').count()) === 1, '25) Ventas: tocar un ticket muestra sus productos con Reimprimir');
    await page.click('[data-spay="__cancel"]');
    check((await page.locator('[data-sale-row]').count()) === 0, '25) Ventas: el filtro "Canceladas" no muestra ventas pagadas');
    await page.click('[data-spay=""]');
    const stock25 = await stock('BEB-0001');
    check(stock25 === before25['BEB-0001'][2] - 1, '25) la venta descontó exacto 1 pieza', `${before25['BEB-0001'][2]} -> ${stock25}`);
    // Reportes
    await page.evaluate(() => show('reports'));
    check((await page.locator('#reportMetrics .rmetric').count()) === 4, '25) Reportes: 4 tarjetas de resumen');
    await page.fill('#reportSearch', 'agua');
    await page.waitForTimeout(200);
    check((await page.locator('#inventoryReport tbody tr').count()) === 1, '25) Reportes: el buscador filtra el inventario');
    await page.check('#reportFull');
    check(/IVA compra/i.test(await page.locator('#inventoryReport').innerText()), '25) Reportes: "Más columnas" muestra IVA');
    await page.click('[data-rtab="range"]'); await page.click('[data-rquick="today"]');
    check(/Total vendido/.test(await page.locator('#rangeReportResult').innerText()), '25) Reportes: "Hoy" genera el reporte por fecha');
    // Usuarios: el PIN no se ve a simple vista
    await page.evaluate(() => show('users'));
    const users25 = await page.locator('#usersTable').innerText();
    check(!/1234/.test(users25) && /••••/.test(users25), '25) Usuarios: el PIN se oculta');
    await page.click('#userNewBtn');
    check(await page.locator('#userDrawer').isVisible(), '25) Usuarios: "Nuevo usuario" abre el formulario');
    await page.fill('#userDisplayName', 'Prueba 25'); await page.fill('#userPassword', '7725'); await page.selectOption('#userRole', 'cajero');
    await page.click('#userForm button.green');
    await page.waitForTimeout(600);
    check(/Prueba 25/.test(await page.locator('#usersTable').innerText()), '25) Usuarios: se da de alta un usuario');
    // Permisos: los interruptores guardan
    await page.evaluate(() => show('permissions'));
    await page.locator('[data-perm="cajero:counts"]').evaluate((el) => { el.checked = true; });
    await page.click('#savePermissionsBtn');
    await page.waitForTimeout(500);
    check(await page.evaluate(() => !!state.rolePermissions?.cajero?.counts), '25) Permisos: el interruptor del cajero se guarda');
    // Diagnóstico: resumen arriba, solo lectura
    await page.evaluate(() => openDiagnostics());
    await page.waitForSelector('#diagDialog[open]', { timeout: 5000 });
    check(/por revisar|Todo en orden/.test(await page.locator('#diagBody .diag-summary').innerText()), '25) Diagnóstico: resumen arriba');
    await page.click('#closeDiagBtn');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();
    // Farmacia encendida por licencia: casilla con palomita y tema Farmacia si nunca eligió uno
    await call('__test_reset', {});
    await seed();
    await call('__test_license', { days: 30, modules: ['farmacia'] });
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    await page.waitForTimeout(300);
    check(await page.evaluate(() => state.pharmacyLicense === true), '25) la caja sabe que la licencia trae farmacia');
    check(await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--accent').trim().toLowerCase() === '#0f766e'), '25) sin tema elegido y con farmacia en la licencia, se ve el tema Farmacia');
    check(!(await page.evaluate(async () => ((await backend('data', {})).settings || {}).theme)), '25) ese tema no se guarda solo (lo guardado no cambia)');
    await page.evaluate(() => show('expiry'));
    await page.waitForTimeout(300);
    const box25 = page.locator('#pharmacyToggle');
    check((await box25.isChecked().catch(() => false)) && (await box25.isDisabled().catch(() => false)), '25) Caducidades: la casilla sale con palomita y bloqueada');
    check(/Licencias \(panel\)/.test(await page.locator('#view-expiry').innerText()), '25) Caducidades: dice "Encendida desde Licencias (panel)"');
    for (const sku of ['BEB-0001', 'P1759000000000ABC', 'GRA-0001']) { const p = await call('__test_get_product', { sku }); check(p.name === before25[sku][0] && p.barcode === before25[sku][1] && p.stock === before25[sku][2], `25) ${sku}: nombre, código y existencia intactos`); }
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // 26) v0.2.27: secciones abiertas, borradores y farmacia (lleva caducidad, ingrediente, equivalentes)
    console.log('\n26) v0.2.27: secciones abiertas, borradores y farmacia');
    await seed();
    const snap26 = async () => { const o = {}; for (const sku of ['BEB-0001', 'P1759000000000ABC', 'GRA-0001']) { const p = await call('__test_get_product', { sku }); o[sku] = [p.name, p.barcode, p.stock]; } return o; };
    const before26 = await snap26();
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    await openCash(page).catch(() => {});
    await page.evaluate(() => { show('products'); openNewProduct(); });
    check(await page.locator('#presentationInput').isVisible() && await page.locator('#descriptionInput').isVisible() && (await page.locator('details#productMore').count()) === 0, '26) Productos: "Más datos" se ve completo, sin desplegar');
    check(await page.locator('#productPharma').isHidden(), '26) sin modo farmacia no aparece nada de farmacia en el producto');
    // borrador de un producto nuevo
    await page.fill('#barcodeInput', '990026');
    await page.fill('#nameInput', 'Borrador 26');
    await page.fill('#priceInput', '15');
    await page.fill('#stockInput', '4');
    await page.evaluate(() => { const c = [...document.getElementById('categoryInput').options].find((o) => o.value); document.getElementById('categoryInput').value = c.value; document.getElementById('categoryInput').dispatchEvent(new Event('change', { bubbles: true })); });
    await page.evaluate(() => show('pos'));
    await page.waitForTimeout(200);
    await page.evaluate(() => show('products'));
    await page.waitForTimeout(300);
    check((await page.locator('#nameInput').inputValue()) === 'Borrador 26' && await page.locator('#draftBanner').isVisible(), '26) salir a cobrar y volver: el producto nuevo sigue ahí como borrador');
    check(!(await page.evaluate(() => state.products.some((p) => p.name === 'Borrador 26'))), '26) el borrador no da de alta nada solo');
    await page.reload();
    await login(page);
    await page.evaluate(() => show('products'));
    await page.waitForTimeout(300);
    check((await page.locator('#nameInput').inputValue()) === 'Borrador 26' && (await page.locator('#stockInput').inputValue()) === '4', '26) el borrador aguanta cerrar y abrir la app');
    await page.click('#productForm button.green');
    await page.waitForFunction(() => state.products.some((p) => p.name === 'Borrador 26'), null, { timeout: 5000 }).catch(() => {});
    const b26 = await page.evaluate(() => state.products.find((p) => p.name === 'Borrador 26'));
    check(!!b26 && b26.stock === 4 && b26.barcode === '990026', '26) al guardar el borrador se da de alta con su existencia (4)');
    check(await page.evaluate(() => localStorage.getItem('tp_product_draft_v1') === null), '26) al guardar, el borrador se borra');
    // una edición NO se guarda al salir (regla de la v0.2.12)
    await page.evaluate(() => editProduct('BEB-0001'));
    await page.fill('#nameInput', 'Cambio 26 sin guardar');
    await page.evaluate(() => show('pos'));
    await page.evaluate(() => show('products'));
    await page.waitForTimeout(200);
    check(!(await page.locator('#editingSku').inputValue()) && (await page.locator('#nameInput').inputValue()) !== 'Cambio 26 sin guardar' && (await call('__test_get_product', { sku: 'BEB-0001' })).name === 'Agua', '26) una edición sin guardar se cancela al salir y no cambia el producto');
    await page.evaluate(() => openNewProduct());
    check(!(await page.locator('#nameInput').inputValue()) && !(await page.locator('#editingSku').inputValue()), '26) Editar → salir → Nuevo producto abre vacío (no pisa a otro)');
    await page.evaluate(() => closeProductForm());
    // Entradas y salidas: lista abierta y borrador
    await page.evaluate(() => { show('movements'); setMoveType('entrada_compra'); });
    check(await page.locator('#moveSku').isVisible() && (await page.locator('details#movePickList').count()) === 0, '26) Entradas: "Elegir de la lista por categoría" se ve sin desplegar');
    await page.evaluate(() => selectMoveProduct('BEB-0001'));
    check(await page.locator('#moveExpiryAsk').isHidden(), '26) sin modo farmacia no se pregunta por caducidad');
    await page.fill('#moveQty', '2');
    await page.evaluate(() => show('pos'));
    await page.reload();
    await login(page);
    await page.evaluate(() => show('movements'));
    await page.waitForTimeout(300);
    check((await page.locator('#moveSku').inputValue()) === 'BEB-0001' && (await page.locator('#moveQty').inputValue()) === '2', '26) Entradas: lo que estabas registrando sigue ahí después de salir y reabrir');
    check((await stock('BEB-0001')) === 10, '26) el borrador de la entrada no mueve la existencia');
    await page.click('#movementForm button.green:not([data-move])');
    await page.waitForTimeout(700);
    check((await stock('BEB-0001')) === 12 && await page.evaluate(() => localStorage.getItem('tp_move_draft_v1') === null), '26) al guardar entra exacto (10 → 12) y el borrador se borra');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();

    // farmacia
    await seed([
      { ...product('EQ-0001', '7501000026001', 'Tempra 500', 0, 0), category: 'Analgésicos', price: 58, ingredient: 'Paracetamol' },
      { ...product('EQ-0002', '7501000026002', 'Paracetamol genérico', 22, 3), category: 'Analgésicos', ingredient: 'paracetamol ' },
      { ...product('EQ-0003', '7501000026003', 'Gasas', 30, 2), category: 'Curación' },
    ]);
    const before26b = await snap26();
    const t26 = (await call('login', { code: '1234' })).sessionToken;
    await call('pharmacy_set', { enabled: true }, t26);
    ({ page, errors, context } = await newPage(browser));
    await login(page);
    await openCash(page).catch(() => {});
    await page.evaluate(() => { window.__TAURI__.shell = { open: (u) => { window.__opened = u; } }; show('products'); openNewProduct(); });
    check(await page.locator('#productPharma').isVisible(), '26) con farmacia el producto muestra "¿Lleva caducidad?" e ingrediente');
    await page.fill('#barcodeInput', '7501000026010');
    await page.fill('#nameInput', 'Paracetamol 750');
    await page.fill('#priceInput', '40');
    await page.fill('#stockInput', '5');
    await page.fill('#ingredientInput', 'Paracetamol');
    await page.evaluate(() => { document.getElementById('categoryInput').value = [...document.getElementById('categoryInput').options].find((o) => o.value).value; });
    await page.click('#productForm button.green');
    await page.waitForTimeout(400);
    check(!(await page.evaluate(() => state.products.some((p) => p.name === 'Paracetamol 750'))), '26) sin contestar "¿Lleva caducidad?" no se da de alta');
    await page.click('#expiryModeChips [data-exp="si"]');
    check(await page.locator('#productLot').isVisible() && await page.locator('#productExpiry').isVisible(), '26) con "Sí" y existencia inicial pide lote y caducidad');
    await page.click('#productForm button.green');
    await page.waitForTimeout(400);
    check(!(await page.evaluate(() => state.products.some((p) => p.name === 'Paracetamol 750'))), '26) sin lote ni caducidad no se da de alta');
    await page.fill('#productLot', 's/l');
    await page.fill('#productExpiry', '2030-05-31');
    await page.click('#productForm button.green');
    await page.waitForFunction(() => state.products.some((p) => p.name === 'Paracetamol 750'), null, { timeout: 5000 }).catch(() => {});
    const np26 = await page.evaluate(() => { const p = state.products.find((x) => x.name === 'Paracetamol 750'); return p && { sku: p.sku, stock: p.stock, mode: p.expiryMode, ing: p.ingredient, lots: lotsOf(p.sku).map((l) => [l.lot, l.expiry, l.qty]) }; });
    check(np26 && np26.stock === 5 && np26.mode === 'si' && np26.ing === 'Paracetamol' && JSON.stringify(np26.lots) === JSON.stringify([['S/L', '2030-05-31', 5]]), '26) el alta guarda la existencia (5) en el lote S/L con su caducidad, el ingrediente y "lleva caducidad"', JSON.stringify(np26));
    // buscar información (Google con nombre e ingrediente)
    await page.evaluate((sku) => editProduct(sku), np26.sku);
    await page.click('#productInfoBtn');
    const url26 = await page.evaluate(() => window.__opened || '');
    check(url26.startsWith('https://www.google.com/search?q=') && /Paracetamol%20750/.test(url26) && /medicamento/.test(url26), '26) "Buscar información" abre Google con el nombre y el ingrediente', url26);
    await page.evaluate(() => closeProductForm());
    // búsqueda por ingrediente y equivalentes
    await page.evaluate(() => show('pos'));
    await page.fill('#saleSearchInput', 'PARACETAMOL');
    await page.dispatchEvent('#saleSearchInput', 'input');
    await page.waitForTimeout(200);
    check((await page.locator('#saleSearchResults [data-add="EQ-0001"]').count()) === 1 && (await page.locator('#saleSearchResults [data-add="EQ-0002"]').count()) === 1 && (await page.locator('#saleSearchResults [data-add="EQ-0003"]').count()) === 0, '26) Venta: buscar el ingrediente encuentra sus productos');
    await page.fill('#saleSearchInput', '');
    await page.dispatchEvent('#saleSearchInput', 'input');
    await page.evaluate(() => addSkuToCart('EQ-0002'));
    await page.waitForTimeout(200);
    const eq26 = await page.locator('#equivBox').innerText().catch(() => '');
    check(await page.locator('#equivBox').isVisible() && /Paracetamol 750/.test(eq26) && !/Tempra/.test(eq26) && /no significa misma dosis/.test(eq26), '26) Equivalentes: muestra solo los que tienen existencia, con la nota de dosis', eq26.replace(/\s+/g, ' '));
    await page.evaluate(() => addSkuToCart('EQ-0001'));
    await page.waitForSelector('#noStockDialog[open]', { timeout: 4000 });
    check(/Paracetamol genérico/.test(await page.locator('#noStockEquiv').innerText()) && await page.locator('#noStockAsk').isVisible(), '26) "Sin existencia" ofrece los equivalentes con existencia y pregunta "¿lleva caducidad?"');
    await page.click('[data-ns-exp="si"]');
    await page.click('#noStockForm button[type="submit"]');
    await page.waitForTimeout(400);
    check((await stock('EQ-0001')) === 0 && await page.locator('#noStockDialog[open]').count() === 1, '26) "Sin existencia" con "Sí" no registra la entrada sin lote ni caducidad');
    await page.fill('#noStockLot', 'T1');
    await page.fill('#noStockExpiry', '2030-01-31');
    await page.click('#noStockForm button[type="submit"]');
    await page.waitForTimeout(800);
    check((await stock('EQ-0001')) === 1 && (await call('__test_get_product', { sku: 'EQ-0001' })).expiryMode === 'si', '26) con lote y caducidad entra exacto (0 → 1) y queda "lleva caducidad"');
    if (await page.locator('#lowStockDialog[open]').count()) await page.click('#lowStockOkBtn');
    // "No lleva": entra sin lote y ya no vuelve a preguntar
    await page.evaluate(() => { show('movements'); setMoveType('entrada_compra'); selectMoveProduct('EQ-0003'); });
    await page.fill('#moveQty', '4');
    await page.click('[data-move-exp="no"]');
    check(await page.locator('#moveLot').isHidden(), '26) con "No lleva" no se piden lote ni caducidad');
    await page.click('#movementForm button.green:not([data-move])');
    await page.waitForTimeout(700);
    check((await stock('EQ-0003')) === 6 && (await call('__test_get_product', { sku: 'EQ-0003' })).expiryMode === 'no', '26) entra exacto (2 → 6) y queda "no lleva caducidad"');
    await page.evaluate(async () => { await loadData(); selectMoveProduct('EQ-0003'); });
    check(await page.locator('#moveExpiryAsk').isHidden(), '26) la pregunta sale una sola vez');
    const after26b = await snap26();
    check(JSON.stringify(after26b) === JSON.stringify(before26b), '26) nombres, códigos y existencias de lo que ya había quedan intactos', JSON.stringify([before26b, after26b]));
    check(JSON.stringify(before26) === JSON.stringify(before26b), '26) la semilla es la misma en las dos partes');
    check(errors.length === 0, 'sin errores de JavaScript', errors.join(' | '));
    await context.close();
  } finally {
    if (browser) await browser.close().catch(() => {});
    server.kill();
  }
  console.log(failures ? `\n${failures} PRUEBA(S) FALLARON: NO se debe publicar.` : '\nTodas las pruebas de pantalla pasaron.');
  process.exit(failures ? 1 : 0);
}

main().catch((e) => { console.error(e); process.exit(1); });

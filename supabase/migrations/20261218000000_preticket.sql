-- =====================================================================
-- Prueba: ver desde el panel el preticket (lo que se está vendiendo en la caja,
-- antes de cobrar). Solo lectura para el panel.
--
-- Solo AGREGA una tabla y una función. No altera tablas, funciones ni la
-- publicación de tiempo real existentes, y no toca productos, ventas ni
-- existencias. Cada caja guarda una sola fila (su ticket en curso), que se
-- reemplaza en cada cambio. El panel la consulta cada pocos segundos.
-- =====================================================================

create table if not exists public.pos_pretickets (
  device_id   uuid primary key references public.pos_devices (id) on delete cascade,
  business_id uuid not null references public.businesses (id) on delete cascade,
  cashier     text,
  items       jsonb not null default '[]'::jsonb,
  item_count  numeric not null default 0,
  total       numeric not null default 0,
  held_count  integer not null default 0,
  client_at   timestamptz,
  updated_at  timestamptz not null default now()
);
create index if not exists pos_pretickets_business_idx on public.pos_pretickets (business_id);

alter table public.pos_pretickets enable row level security;
revoke all on public.pos_pretickets from public, anon, authenticated;
grant select on public.pos_pretickets to authenticated;
create policy "miembros leen" on public.pos_pretickets
  for select to authenticated using (private.is_member(business_id));

-- La caja (con su token) sube su ticket en curso. Se limpian y acotan los datos:
-- hasta 200 renglones, textos cortos y el total se calcula aquí.
create or replace function public.pos_preticket_push(p_token text, p_ticket jsonb)
returns jsonb
language plpgsql volatile security definer set search_path = '' as $$
declare
  d       public.pos_devices;
  t       jsonb := private.obj(p_ticket);
  v_line  jsonb;
  v_items jsonb := '[]'::jsonb;
  v_qty   numeric;
  v_price numeric;
  v_count numeric := 0;
  v_total numeric := 0;
  v_n     int := 0;
begin
  d := private.approved_device(p_token);
  for v_line in select * from jsonb_array_elements(private.arr(t -> 'items')) loop
    exit when v_n >= 200;
    if jsonb_typeof(v_line) <> 'object' then continue; end if;
    v_qty := coalesce(private.num(v_line -> 'qty'), 0);
    v_price := coalesce(private.num(v_line -> 'price'), 0);
    if v_qty < 0 or v_qty > 100000 or v_price < 0 or v_price > 10000000 then continue; end if;
    v_items := v_items || jsonb_build_array(jsonb_build_object(
      'sku', private.txt(v_line -> 'sku', 80),
      'barcode', private.txt(v_line -> 'barcode', 40),
      'name', private.txt(v_line -> 'name', 120),
      'presentation', private.txt(v_line -> 'presentation', 60),
      'qty', v_qty,
      'price', v_price));
    v_count := v_count + v_qty;
    v_total := v_total + v_qty * v_price;
    v_n := v_n + 1;
  end loop;

  insert into public.pos_pretickets as p
    (device_id, business_id, cashier, items, item_count, total, held_count, client_at, updated_at)
  values (d.id, d.business_id, private.txt(t -> 'cashier', 80), v_items, v_count, round(v_total, 2),
          least(greatest(coalesce(private.num(t -> 'heldCount'), 0), 0), 99)::int,
          private.ts(t ->> 'at'), now())
  on conflict (device_id) do update set
    business_id = excluded.business_id, cashier = excluded.cashier, items = excluded.items,
    item_count = excluded.item_count, total = excluded.total, held_count = excluded.held_count,
    client_at = excluded.client_at, updated_at = now();

  return jsonb_build_object('ok', true, 'lines', v_n);
end $$;

revoke all on function public.pos_preticket_push(text, jsonb) from public, anon, authenticated;
grant execute on function public.pos_preticket_push(text, jsonb) to anon;

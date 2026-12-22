-- Módulos por licencia (v0.2.23 en adelante): el superadmin enciende "farmacia"
-- (lotes y caducidad) desde Licencias y la caja lo recibe en su licencia firmada.
--
-- Solo agrega: una columna vacía por defecto, una función nueva y el dato
-- `modules` en lo que ya devuelve pos_license. No cambia pagos, fechas, bloqueo,
-- productos, ventas ni inventario de ningún negocio.
-- La Edge Function `licencia` no cambia: firma tal cual lo que devuelve pos_license.

-- 1. Columna nueva (vacía en todos los negocios)
alter table public.licenses add column if not exists modules text[] not null default '{}';

-- El panel (solo superadmin, por la política "solo superadmin") puede leerla.
grant select (modules) on public.licenses to authenticated;

-- 2. Encender o apagar módulos de un negocio (solo superadmin)
create or replace function public.lic_set_modules(p_business_id uuid, p_modules text[]) returns text[]
language plpgsql volatile security definer set search_path = '' as $$
declare
  v_mods text[];
  v_bad  text;
begin
  perform private.require_superadmin();
  -- limpia: minúsculas, sin espacios, sin repetidos, en orden
  select coalesce(array_agg(distinct m order by m), '{}') into v_mods
  from (select lower(btrim(x)) as m from unnest(coalesce(p_modules, '{}')) x) s
  where m <> '';
  -- por ahora el único módulo que existe es "farmacia"
  select m into v_bad from unnest(v_mods) m where m not in ('farmacia') limit 1;
  if v_bad is not null then
    raise exception 'Módulo desconocido: %', v_bad using errcode = '22023';
  end if;
  update public.licenses set modules = v_mods, updated_at = now(), updated_by = auth.uid()
  where business_id = p_business_id;
  if not found then
    raise exception 'Ese negocio todavía no tiene licencia definida' using errcode = 'P0002';
  end if;
  return v_mods;
end $$;

-- 3. Lo que recibe la caja: lo mismo de antes más `modules`
create or replace function public.pos_license(p_token text) returns jsonb
language plpgsql stable security definer set search_path = '' as $$
declare d public.pos_devices; b public.businesses; l public.licenses; p public.app_policy;
begin
  d := private.approved_device(p_token);
  select * into b from public.businesses where id = d.business_id;
  select * into l from public.licenses where business_id = d.business_id;
  select * into p from public.app_policy where id;
  return jsonb_build_object(
    'business_id', b.id,
    'license_key', b.license_key,
    'device_id', d.id,
    'has_license', l.business_id is not null,
    'cut_day', l.cut_day,
    'monthly_amount', l.monthly_amount,
    'paid_until', l.paid_until,
    'enforce', coalesce(l.enforce, false),
    'unlock_secret', l.unlock_secret,
    'modules', coalesce(to_jsonb(l.modules), '[]'::jsonb),
    'min_version', p.min_version,
    'contact', p.contact_text,
    'min_version_deadline', case when p.min_version is null then null else p.min_version_set_at + interval '7 days' end,
    'server_time', now()
  );
end $$;

-- Permisos (los mismos de antes para pos_license; la función nueva solo para el panel)
revoke all on function public.lic_set_modules(uuid, text[]) from public, anon, authenticated;
grant execute on function public.lic_set_modules(uuid, text[]) to authenticated;
revoke all on function public.pos_license(text) from public, anon, authenticated;
grant execute on function public.pos_license(text) to anon;

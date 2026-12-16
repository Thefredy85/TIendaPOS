-- =====================================================================
-- Prueba: vender desde el panel web (celular o computadora).
-- Solo agrega una función; no crea ni altera tablas y no toca productos ni
-- existencias. La web deja una orden "sale_create" en pos_commands y la caja
-- la aplica con las mismas reglas que una venta normal (apply_sale_create en
-- src-tauri/src/main.rs): caja abierta y sin vender lo que no hay.
-- Venden el superadmin y el dueño.
-- =====================================================================

create or replace function public.panel_create_sale(
  p_business_id uuid, p_items jsonb, p_payment_method text)
returns uuid
language plpgsql volatile security definer set search_path = '' as $$
declare v_id uuid; v_line jsonb; v_items jsonb := '[]'::jsonb; v_qty numeric; v_sku text;
begin
  if not private.is_owner(p_business_id) then
    raise exception 'No autorizado' using errcode = '42501';
  end if;
  if p_payment_method not in ('Efectivo', 'Tarjeta', 'Transferencia') then
    raise exception 'Forma de pago no permitida: %', p_payment_method using errcode = '22023';
  end if;
  if p_items is null or jsonb_typeof(p_items) <> 'array'
     or jsonb_array_length(p_items) = 0 or jsonb_array_length(p_items) > 100 then
    raise exception 'El ticket está vacío o tiene demasiados productos' using errcode = '22023';
  end if;
  for v_line in select * from jsonb_array_elements(p_items) loop
    v_sku := btrim(coalesce(v_line ->> 'sku', ''));
    begin
      v_qty := (v_line ->> 'qty')::numeric;
    exception when others then
      v_qty := null;
    end;
    if v_sku = '' or v_qty is null or v_qty <= 0 or v_qty > 10000 then
      raise exception 'Hay una cantidad que no es válida' using errcode = '22023';
    end if;
    if not exists (select 1 from public.pos_products
                    where business_id = p_business_id and internal_id = v_sku
                      and deleted_at is null and active) then
      raise exception 'Un producto del ticket ya no existe o está desactivado' using errcode = 'P0002';
    end if;
    -- solo se guarda lo necesario; el precio lo pone la caja
    v_items := v_items || jsonb_build_array(jsonb_build_object('sku', v_sku, 'qty', v_qty));
  end loop;
  insert into public.pos_commands (business_id, type, payload, created_by)
  values (p_business_id, 'sale_create',
          jsonb_build_object('items', v_items, 'paymentMethod', p_payment_method,
                             'by', private.current_email()),
          auth.uid())
  returning id into v_id;
  return v_id;
end $$;

revoke all on function public.panel_create_sale(uuid, jsonb, text) from public, anon, authenticated;
grant execute on function public.panel_create_sale(uuid, jsonb, text) to authenticated;

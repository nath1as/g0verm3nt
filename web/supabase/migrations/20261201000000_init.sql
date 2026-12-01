-- Schema from docs/specs/AUTH.md A9 (Revision 2). Users live in Supabase Auth (auth.users).
-- Row-level security is enabled on every table with NO policies: the anon and authenticated keys can
-- read and write nothing. Only the service-role key (server code in the Worker) bypasses RLS.

create table public.devices (
  id uuid primary key default gen_random_uuid(),
  user_id uuid not null references auth.users (id) on delete cascade,
  name text not null,
  refresh_hash text not null unique,
  created_at timestamptz not null default now(),
  last_used_at timestamptz,
  revoked_at timestamptz
);
create index devices_user_id_idx on public.devices (user_id);

create table public.device_codes (
  device_code_hash text primary key,
  user_code_hash text not null unique,
  client_name text not null,
  status text not null check (status in ('pending', 'approved', 'denied')),
  user_id uuid references auth.users (id) on delete cascade,
  created_at timestamptz not null default now(),
  expires_at timestamptz not null,
  last_polled_at timestamptz
);
create index device_codes_expires_at_idx on public.device_codes (expires_at);

create table public.invites (
  code_hash text primary key,
  created_by uuid not null,
  max_uses int not null check (max_uses > 0),
  uses int not null default 0,
  expires_at timestamptz,
  created_at timestamptz not null default now()
);

create table public.tenants (
  id uuid primary key default gen_random_uuid(),
  user_id uuid not null unique references auth.users (id) on delete cascade,
  status text not null check (status in ('active', 'suspended')),
  source text not null check (source in ('invite', 'subscription')),
  endpoint text,
  created_at timestamptz not null default now()
);

create table public.tenant_deletions (
  tenant_id uuid primary key,
  requested_at timestamptz not null default now(),
  completed_at timestamptz
);

create table public.rate_limits (
  key text not null,
  window_start timestamptz not null,
  count int not null,
  primary key (key, window_start)
);
create index rate_limits_window_start_idx on public.rate_limits (window_start);

alter table public.devices enable row level security;
alter table public.device_codes enable row level security;
alter table public.invites enable row level security;
alter table public.tenants enable row level security;
alter table public.tenant_deletions enable row level security;
alter table public.rate_limits enable row level security;

-- Belt and braces: also remove the default table grants from the browser-facing roles.
revoke all on public.devices, public.device_codes, public.invites, public.tenants,
  public.tenant_deletions, public.rate_limits from anon, authenticated;

-- A8: atomic redeem. One statement block: lock the invite row, check, increment, create the tenant.
-- A unique violation (same user redeeming twice at once) rolls the increment back.
create function public.redeem_invite(p_user_id uuid, p_code_hash text)
returns jsonb
language plpgsql
set search_path = ''
as $$
declare
  v_inv public.invites%rowtype;
  v_tenant public.tenants%rowtype;
begin
  if exists (select 1 from public.tenants where user_id = p_user_id) then
    return jsonb_build_object('result', 'already_has_tenant');
  end if;

  select * into v_inv from public.invites where code_hash = p_code_hash for update;
  if not found then
    return jsonb_build_object('result', 'invalid');
  end if;
  if v_inv.expires_at is not null and v_inv.expires_at <= now() then
    return jsonb_build_object('result', 'expired');
  end if;
  if v_inv.uses >= v_inv.max_uses then
    return jsonb_build_object('result', 'exhausted');
  end if;

  update public.invites set uses = uses + 1 where code_hash = p_code_hash;
  insert into public.tenants (user_id, status, source, endpoint)
    values (p_user_id, 'active', 'invite', null)
    returning * into v_tenant;

  return jsonb_build_object('result', 'ok', 'tenant', to_jsonb(v_tenant));
exception when unique_violation then
  return jsonb_build_object('result', 'already_has_tenant');
end;
$$;

-- Fixed-window counter; returns the new count.
create function public.rate_limit_hit(p_key text, p_window_start timestamptz)
returns int
language sql
set search_path = ''
as $$
  insert into public.rate_limits (key, window_start, count)
  values (p_key, p_window_start, 1)
  on conflict (key, window_start) do update set count = public.rate_limits.count + 1
  returning count;
$$;

revoke all on function public.redeem_invite(uuid, text), public.rate_limit_hit(text, timestamptz)
  from public, anon, authenticated;
grant execute on function public.redeem_invite(uuid, text), public.rate_limit_hit(text, timestamptz)
  to service_role;

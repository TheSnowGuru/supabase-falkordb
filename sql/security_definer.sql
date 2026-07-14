-- FalkorDB Wasm FDW: controlled access via SECURITY DEFINER functions.
--
-- Foreign tables do not support row level security. Keep them in a private
-- schema (see sql/setup.sql) and expose only vetted queries to your app
-- through SECURITY DEFINER functions like the ones below.

-- Read-only accessor with an optional filter. The function runs with its
-- owner's privileges, so callers never need direct access to the foreign
-- table or the private schema.
create or replace function public.get_riders(p_team text default null)
returns table (name text, team text)
language sql
security definer
set search_path = falkordb_private, public
as $$
  select name, team
  from falkordb_private.riders
  where p_team is null or team = p_team;
$$;

revoke all on function public.get_riders(text) from public;
grant execute on function public.get_riders(text) to authenticated;

-- Controlled write path. Validate inputs here before they reach the graph;
-- the FDW binds all values as Cypher parameters (no string splicing), but
-- business-level validation belongs in this layer.
create or replace function public.add_rider(p_name text, p_team text)
returns void
language plpgsql
security definer
set search_path = falkordb_private, public
as $$
begin
  if p_name is null or length(trim(p_name)) = 0 then
    raise exception 'rider name is required';
  end if;
  if p_team is null or length(trim(p_team)) = 0 then
    raise exception 'team name is required';
  end if;

  insert into falkordb_private.riders (name, team)
  values (trim(p_name), trim(p_team));
end;
$$;

revoke all on function public.add_rider(text, text) from public;
-- grant to service_role only: writes should go through your backend
grant execute on function public.add_rider(text, text) to service_role;

-- Tip: for PostgREST/Data API exposure, these functions are callable via
--   POST /rest/v1/rpc/get_riders  { "p_team": "Yamaha" }
-- while the underlying foreign tables stay private.

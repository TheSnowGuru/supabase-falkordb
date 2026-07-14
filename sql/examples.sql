-- FalkorDB Wasm FDW: example foreign tables and queries.
-- Assumes sql/setup.sql has been run (server 'falkordb_server' exists and
-- schema 'falkordb_private' is created).

-- ---------------------------------------------------------------------------
-- Example 1: read/write table over a graph pattern (MotoGP demo graph)
-- ---------------------------------------------------------------------------
-- Column names must match the RETURN aliases of the base query. The optional
-- '_attrs' jsonb column receives the full source row as JSON.

create foreign table falkordb_private.riders (
  name text,
  team text,
  _attrs jsonb
)
server falkordb_server
options (
  graph 'MotoGP',
  query 'MATCH (r:Rider)-[:rides]->(t:Team) RETURN r.name AS name, t.name AS team',
  rowid_column 'name',
  insert_query 'CREATE (r:Rider {name: $name})-[:rides]->(:Team {name: $team})',
  update_query 'MATCH (r:Rider {name: $rowid})-[:rides]->(t:Team) SET r.name = $name, t.name = $team',
  delete_query 'MATCH (r:Rider {name: $rowid}) DETACH DELETE r'
);

-- Simple reads. WHERE / ORDER BY / LIMIT on plain columns are pushed down
-- to FalkorDB automatically:
select * from falkordb_private.riders;
select name from falkordb_private.riders where team = 'Yamaha';
select * from falkordb_private.riders order by name limit 10;

-- Writes run the parameterized Cypher templates above ($rowid is bound from
-- rowid_column, other parameters from the column values):
insert into falkordb_private.riders (name, team) values ('Marc Marquez', 'Honda');
update falkordb_private.riders set team = 'Ducati' where name = 'Marc Marquez';
delete from falkordb_private.riders where name = 'Marc Marquez';

-- ---------------------------------------------------------------------------
-- Example 2: graph entities as jsonb (nodes/edges/paths need jsonb columns)
-- ---------------------------------------------------------------------------

create foreign table falkordb_private.rider_nodes (
  rider jsonb,
  team jsonb,
  _attrs jsonb
)
server falkordb_server
options (
  graph 'MotoGP',
  query 'MATCH (r:Rider)-[:rides]->(t:Team) RETURN r AS rider, t AS team',
  readonly 'true'
);

-- Drill into node properties with jsonb operators:
select
  rider->'properties'->>'name' as rider_name,
  team->'properties'->>'name'  as team_name
from falkordb_private.rider_nodes;

-- ---------------------------------------------------------------------------
-- Example 3: aggregations computed inside FalkorDB
-- ---------------------------------------------------------------------------

create foreign table falkordb_private.team_sizes (
  team text,
  riders bigint
)
server falkordb_server
options (
  graph 'MotoGP',
  query 'MATCH (r:Rider)-[:rides]->(t:Team) RETURN t.name AS team, count(r) AS riders',
  readonly 'true'
);

select * from falkordb_private.team_sizes order by riders desc;

-- ---------------------------------------------------------------------------
-- Example 4: discovery meta tables
-- ---------------------------------------------------------------------------
-- Created by IMPORT FOREIGN SCHEMA (see sql/setup.sql), or manually:

create foreign table falkordb_private.falkordb_graphs (
  name text,
  _attrs jsonb
)
server falkordb_server
options (object 'graphs');

create foreign table falkordb_private.falkordb_labels (
  label text,
  _attrs jsonb
)
server falkordb_server
options (object 'labels', graph 'MotoGP');

select * from falkordb_private.falkordb_graphs;
select * from falkordb_private.falkordb_labels;

-- ---------------------------------------------------------------------------
-- Example 5: joining graph data with regular Postgres tables (GraphRAG-style)
-- ---------------------------------------------------------------------------
-- Foreign tables behave like any table in SQL, so you can join FalkorDB
-- knowledge-graph results directly with your application data:
--
-- select u.email, k.entity, k.relation
-- from public.users u
-- join falkordb_private.knowledge_edges k on k.user_id = u.id::text;

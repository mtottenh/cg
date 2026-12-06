# Runbook: re-parse demos for per-player rounds played

**Why.** Before demo-stats `v0.3.0`, every player in a demo was credited
with every round of the map. Anyone who was only in warmup, or who
joined or left mid-map, got too many rounds, so their ADR came out too
low. Verified in prod on 2026-12-06: on match 3 map 2
(`2026-11-28_22-22-54_3_de_anubis_Ultimate_Crew_Reloaded_vs_Cloud_7.dem`),
Jiffz was only in warmup but was credited with 17 rounds. His match ADR
showed (1121 + 0) / (19 + 17) = **31.1** instead of 1121 / 19 = **59.0**,
and he was in the map-2 lineup. Louj. has the same problem in
`2026-11-26_21-07-46_2_de_nuke_Nova_My_Dead_Body_vs_The_Eggecutiners.dem`.

**What changed.**

- demo-stats `v0.3.0` writes stats JSON `schema_version` 4. Each
  `player_summaries[*]` now has a `rounds_played` field: the live rounds
  in which the player's pawn was on T or CT at the round's freeze-end
  tick. `adr` is `damage_dealt / rounds_played`. Players with 0 rounds are
  **left out** of the JSON.
- Portal (this branch):
  - The `rounds_played` stat fact uses the per-player value. A player
    with `rounds_played: 0` gets no facts.
  - Migration `0108` adds `demo_players.rounds_played`. `adr` is
    recomputed from it.
  - Lineup materialization skips players with 0 rounds.
  - Stats JSON at schema 3 or older still uses the map total.

Re-parsing old demos is not automatic. demo-stats skips any demo that
already has a stats file, and the portal only re-fetches stats for demos
in `pending`. This runbook does both steps.

Conventions follow `deploy/DEPLOY-RUNBOOK.md`: run `just` recipes from
`deploy/`, connect as `ops@<portal host>`, and use the `portal_prod`
database. Admin API calls go through `deploy/scripts/portal-admin-call.py`
on the portal host, which mints a 5-minute admin token from
`/etc/portal/api.env`.

---

## 0. Order of deploys

1. **API + scanner first**, from a release that contains migration
   `0108_demo_players_rounds_played.sql`: `just deploy vX.Y.Z`. This
   release has three effects:
   - The API stores `rounds_played` and skips 0-round players in lineups.
   - The scanner passes the new field through.
   - Old stats JSON keeps working unchanged.
2. **Then demo-stats** `v0.3.0`: tag it, let the release workflow build
   the deb, bump `demo_stats` in `deploy/versions.yml`, then run
   `just deploy-demo-stats-release v0.3.0`.

If demo-stats goes first, nothing breaks. An older scanner just drops
`rounds_played` on the way to `demo_players`: the ADR is still right
because the summary's `adr` is already per-player, and 0-round players
are missing from the JSON anyway. Deploy the API first all the same, so
that `demo_players.rounds_played` is populated from the first re-parse.

After the deploy, check the version:

```bash
just ssh
curl -s localhost:3100/health            # {"status":"ok","parsed":N,"pending":0,"failed":F}
dpkg-query -W portal-demo-stats          # 0.3.0
```

New demos are correct from this point. The rest of this runbook fixes
the demos already parsed.

## 1. Canary: the de_anubis demo

Do one demo end to end before the bulk run. On the portal host:

```bash
D=/var/lib/portal-demo-stats
NAME=2026-11-28_22-22-54_3_de_anubis_Ultimate_Crew_Reloaded_vs_Cloud_7
sudo ls -l $D/demos/$NAME.dem* $D/stats/$NAME.dem.stats.json
```

- If the demo file is missing from `$D/demos/` and the S3 source is
  configured, the next scan downloads it again. A demo from the legacy
  bucket that is no longer in S3 cannot be re-parsed: skip it and note
  it.
- Move the old stats aside so you can roll back. Moving it out of
  `stats/` is also what triggers the re-parse:

```bash
sudo install -d -o portal -g portal $D/stats.pre-0.3.0
sudo mv $D/stats/$NAME.dem.stats.json $D/stats.pre-0.3.0/
sudo journalctl -fu portal-demo-stats     # wait for "parsing …" then "wrote …" (≤ 1 scan interval + parse)
```

Check the new JSON. Expect schema 4, Jiffz absent, and every player
with a `rounds_played`:

```bash
sudo jq '{schema_version, rounds: (.rounds|length),
          players: [.player_summaries[] | {player_name, rounds_played, damage_dealt, adr}]}' \
  $D/stats/$NAME.dem.stats.json
```

Requeue the demo in the portal. Requeue only after the old stats file has
been moved: a requeued demo whose old stats file is still served gets the
old numbers again. While demo-stats has no file for the demo, the scanner
logs "not yet parsed" and leaves the demo pending, which is harmless.

```bash
DEMO_ID=$(sudo -u portal psql -d portal_prod -Atc \
  "SELECT id FROM demos WHERE file_name LIKE '$NAME%'")
sudo python3 - "$DEMO_ID" <<'PY'
import importlib.util, sys
spec = importlib.util.spec_from_file_location("pac", "/usr/local/sbin/portal-admin-call.py")
pac = importlib.util.module_from_spec(spec); spec.loader.exec_module(pac)
tok = pac.mint_token(pac.read_jwt_secret(pac.DEFAULT_ENV_FILE),
                     pac.DEFAULT_USER_ID, pac.DEFAULT_PLAYER_ID, pac.DEFAULT_USERNAME)
for demo_id in sys.argv[1:]:
    status, body = pac.call(pac.DEFAULT_BASE_URL, f"/v1/admin/demos/{demo_id}/requeue", tok, {})
    print(demo_id, status)
PY
```

(Adjust the path to wherever `portal-admin-call.py` lives on the host.
It is not packaged, so copy it over with `scp` if needed. `call()` sends
a POST only when it is given a body, so pass `{}`.)

The scanner polls pending demos every `SCANNER_PROCESSING_INTERVAL_SECS`
(default 60 s, in batches of 50). When it resubmits, the API's
`save_demo_stats` does the following, so no further action is needed:

- deletes and re-inserts `demo_players` (with `rounds_played` and the
  per-player `adr`) and re-resolves player identities;
- rebuilds the demo-derived lineup of every match the demo is linked to;
- runs the auto-link pass, if it is enabled;
- replaces the demo's `demo_player_stats` facts, including per-player
  `rounds_played`.

Verify:

```sql
-- demo row back to ready, Jiffz gone, rounds recorded
SELECT d.status, dp.player_name, dp.rounds_played, dp.damage, round(dp.adr::numeric,1)
FROM demos d JOIN demo_players dp ON dp.demo_id = d.id
WHERE d.id = '<DEMO_ID>' ORDER BY dp.team_name, dp.player_name;

-- facts: per-player rounds, none for the warmup-only player
SELECT steam_id, value FROM demo_player_stats
WHERE demo_id = '<DEMO_ID>' AND stat_key = 'rounds_played' ORDER BY steam_id;

-- map-2 lineup no longer has Jiffz
SELECT ml.registration_id, p.display_name, mlp.game_number
FROM match_lineup_players mlp
JOIN match_lineups ml ON ml.id = mlp.lineup_id
JOIN players p ON p.id = mlp.player_id
WHERE mlp.source = 'demo'
  AND ml.match_id IN (SELECT match_id FROM demo_match_links WHERE demo_id = '<DEMO_ID>')
ORDER BY mlp.game_number NULLS FIRST, ml.registration_id, p.display_name;
```

On the site, Jiffz's ADR for match 3 should now be **59.0** (player stats
leaderboard, or the tournament's stats leaderboard).

## 2. Bulk re-parse

### 2a. Inventory

List the CS2 demos that need re-parsing. That is every demo that has
stats: a joiner or leaver inflates ADR in any demo, not only the
warmup cases.

```sql
\copy (SELECT d.id, d.file_name FROM demos d JOIN games g ON g.id = d.game_id
       WHERE g.plugin_id = 'cs2' AND d.status = 'ready' AND d.stats_json IS NOT NULL
       ORDER BY d.discovered_at) TO '/tmp/reparse-demos.tsv'
```

Spot-check which demos look like the bug. They have an all-zero player
row, usually someone who was only in warmup:

```sql
SELECT d.file_name, dp.player_name FROM demo_players dp JOIN demos d ON d.id = dp.demo_id
WHERE dp.kills = 0 AND dp.deaths = 0 AND dp.assists = 0 AND dp.damage = 0
ORDER BY d.discovered_at;
```

Check that each listed demo is still on local disk (or in S3) before you
move its stats file. A demo that cannot be re-parsed keeps its old stats:
leave its stats file in place.

```bash
D=/var/lib/portal-demo-stats
cut -f2 /tmp/reparse-demos.tsv | while read -r f; do
  base=${f%.bz2}; base=${base%.dem}
  ls $D/demos/"$base".dem* >/dev/null 2>&1 || echo "MISSING LOCALLY: $f"
done
```

### 2b. Move the old stats aside

```bash
sudo install -d -o portal -g portal $D/stats.pre-0.3.0
cut -f2 /tmp/reparse-demos.tsv | while read -r f; do
  base=${f%.bz2}; base=${base%.dem}
  [ -f "$D/stats/$base.dem.stats.json" ] && sudo mv "$D/stats/$base.dem.stats.json" $D/stats.pre-0.3.0/
done
```

demo-stats parses one demo at a time. Each demo takes two parser passes:
the events, then a tick sample of `team_num`. This is roughly twice the
0.2.x CPU per demo. Watch progress until `pending` reaches 0:

```bash
watch -n 30 'curl -s localhost:3100/health'
sudo journalctl -u portal-demo-stats --since "1 hour ago" | grep -E "wrote|failed|team sampling"
```

- `failed > 0`: a demo that fails 3 times is given up on. Its entry is in
  `$D/parse-attempts.json`; delete the entry and restart the service to
  retry. Until then the portal has no stats for it. To keep the old
  numbers instead, move its old file back from `stats.pre-0.3.0/`.
- `per-round team sampling failed …` (warn): that demo fell back to the
  old crediting of every player with every round. Note the file. Its
  numbers are no worse than before.

### 2c. Requeue in the portal

Requeue only demos whose new stats file now exists. Run the same Python
snippet as step 1 with every ID on the command line. The token lasts 5
minutes, so for hundreds of demos run it in chunks of about 100:

```bash
cut -f1,2 /tmp/reparse-demos.tsv | while IFS=$'\t' read -r id f; do
  base=${f%.bz2}; base=${base%.dem}
  [ -f "$D/stats/$base.dem.stats.json" ] && echo "$id"
done > /tmp/reparse-ready.txt
split -l 100 /tmp/reparse-ready.txt /tmp/reparse-chunk.
for c in /tmp/reparse-chunk.*; do sudo python3 - $(cat "$c") <<'PY'
# (same body as the step-1 snippet)
PY
done
```

Requeued demos show as `pending` in admin → Demos until the scanner
resubmits them, at 50 per `SCANNER_PROCESSING_INTERVAL_SECS`. Wait until
none are left:

```sql
SELECT d.status, count(*) FROM demos d JOIN games g ON g.id = d.game_id
WHERE g.plugin_id = 'cs2' GROUP BY d.status;   -- pending should drain back to ~0
```

### 2d. Rebuild lineups (belt and braces)

Resubmission already rebuilds lineups for linked demos. Run the admin
rebuild per match anyway, to cover the case below. If one side of a map
ends up with **no** eligible players, the materializer does not touch
that side, so stale `demo` rows for it would remain.

```sql
\copy (SELECT DISTINCT tm.tournament_id, l.match_id FROM demo_match_links l
       JOIN tournament_matches tm ON tm.id = l.match_id) TO '/tmp/reparse-matches.tsv'
```

```python
# per (tournament_id, match_id) row, with a token from mint_token(...)
pac.call(pac.DEFAULT_BASE_URL,
         f"/v1/admin/tournaments/{tid}/matches/{mid}/lineups/rebuild", tok, {})
```

This is the same rebuild as the "Rebuild lineups" button on the admin
match diagnostics page.

## 3. Verify

```sql
-- nothing left on the old schema (NULL rounds) among re-parsed demos
SELECT count(*) FROM demo_players dp JOIN demos d ON d.id = dp.demo_id
JOIN games g ON g.id = d.game_id
WHERE g.plugin_id = 'cs2' AND d.status = 'ready' AND dp.rounds_played IS NULL;

-- no demo lineup row for a player the demo shows in no round
SELECT ml.match_id, mlp.player_id, mlp.game_number
FROM match_lineup_players mlp JOIN match_lineups ml ON ml.id = mlp.lineup_id
JOIN demo_match_links l ON l.match_id = ml.match_id
 AND l.game_number IS NOT DISTINCT FROM mlp.game_number
JOIN demo_players dp ON dp.demo_id = l.demo_id AND dp.player_id = mlp.player_id
WHERE mlp.source = 'demo' AND dp.rounds_played = 0;

-- per-player rounds never exceed the map
SELECT d.file_name, dp.player_name, dp.rounds_played, d.metadata->>'total_rounds'
FROM demo_players dp JOIN demos d ON d.id = dp.demo_id
WHERE dp.rounds_played > (d.metadata->>'total_rounds')::int;
```

The first query should return 0, except for demos you deliberately
skipped. The other two should return no rows. Recheck Jiffz (59.0) and
Louj. on the site.

## 4. What this does not fix

- **Legacy cumulative profile stats** (`player_game_profiles.game_specific_stats`:
  profile-page K/D, ADR and rounds) are added up once, when a match
  completes, and nothing replays them. Matches completed before this fix
  keep the inflated `rounds_played` and `matches_played` there.
  Leaderboards and awards read `demo_player_stats` facts, which this
  runbook does rebuild.
- **Finalized awards** keep the standings they were finalized with.
  Re-finalize them if an award depended on ADR or rounds.

## 5. Roll back

```bash
just deploy-demo-stats-release v0.2.2
sudo bash -c 'mv /var/lib/portal-demo-stats/stats.pre-0.3.0/*.dem.stats.json /var/lib/portal-demo-stats/stats/'
```

Then requeue the same demo IDs (step 2c) so the portal re-ingests the old
numbers. The API change is backward compatible: schema-3 JSON leaves
`rounds_played` NULL and the old behaviour applies. Only roll the API
back as well if the migration itself is the problem. The new column is
nullable and nothing else reads it.

Once you are satisfied, delete `stats.pre-0.3.0/`.

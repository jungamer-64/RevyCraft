# 設定と reload 運用

- 対象読者: `runtime/server.toml` を編集し、手動 `reload` や admin surface を運用する人
- この文書で扱う範囲: 設定ファイルの選ばれ方、relative path、`reload` mode、watch `reload`、`failure policy`、admin surface の運用ルール
- この文書で扱わないこと: package / release bundle 手順、runtime 内部の manager 分割、`core` migration の実装詳細
- 関連文書: [`operational-playbook.md`](operational-playbook.md)、[`../contributors/core-reload-runtime-design.md`](../contributors/core-reload-runtime-design.md)

この文書は、`runtime/server.toml` の解釈、relative path 解決、`reload runtime <mode>`、admin surface の正本です。ここで扱う reload は現在の operator surface である `reload runtime artifacts / topology / core / full` であり、旧 `reload plugins` / `reload generation` / `reload config` は扱いません。package / 起動 / release bundle の入口は [`getting-started.md`](getting-started.md)、日常運用のチェックリストは [`operational-playbook.md`](operational-playbook.md) を参照してください。

## `config` file の選ばれ方

`server-bootstrap` は次の順で config path を決めます。

1. `REVY_SERVER_CONFIG`
2. `runtime/server.toml`

選ばれた path が存在しない場合は fail-fast で boot error になります。`ServerConfig::default()` への fallback は行いません。手動 `reload` / watch `reload` が config を再読込するときも同じで、選ばれた path が無ければ reload error になります。

`package-plugins` と `build-release-bundles` は別の既定 path を持ちます。そちらは [`getting-started.md`](getting-started.md) を参照してください。

## relative path 解決

TOML file が存在して読み込まれる場合、relative path はその TOML file の親 directory を基準に解決されます。現在の実装でこの挙動になる主な key は次です。

- `static.bootstrap.world_dir`
- `static.plugins.plugins_dir`
- `live.admin.surfaces.<instance>.config`

補足:

- `static.bootstrap.world_dir` を省略すると、`<config-dir>/<level_name>` が使われます。`level_name` の既定値は `"world"` です。
- `static.plugins.plugins_dir` を省略すると、`<config-dir>/plugins` が使われます。
- `live.admin.surfaces.<instance>.config` を指定した場合、その path は存在する file へ解決される必要があります。file の中身は host では解釈されず、surface plugin にそのまま渡されます。

## 設定セクションと restart 境界

| セクション | 主な役割 | 反映方法 |
| --- | --- | --- |
| `static.bootstrap.online_mode` / `level_type` / `world_dir` / `storage_profile` | auth mode、world layout、world data path、storage profile | restart-required |
| `static.bootstrap.level_name` / `game_mode` / `difficulty` / `view_distance` | core meta と gameplay 初期値 | `reload runtime core` または `reload runtime full` |
| `static.plugins` | plugins dir、plugin ABI range | restart-required |
| `static.admin.principals.*` | permissions | `reload runtime full` |
| `live.network.server_ip` / `server_port` / `motd` | listener bind と status 表示 | `reload runtime topology` または `reload runtime full` |
| `live.network.max_players` | listener status と core meta | `reload runtime topology` / `reload runtime core` / `reload runtime full` |
| `live.topology` | adapter 有効化、Bedrock 有効化、watch flag、drain | `reload runtime topology` または `reload runtime full` |
| `live.plugins` | allowlist、buffer limits、failure policy、watch flag | `reload runtime full` |
| `live.profiles` | auth / bedrock auth / gameplay profile selection | `reload runtime full` |
| `live.admin.surfaces.*` | admin surface selection、surface profile、plugin-owned config path | `reload runtime full` |

`static.bootstrap.level_type` は現在 `"flat"` のみ対応です。`storage_profile` は restart-required のままです。

## 実行時 selection の基本

plugin package が `runtime/plugins/` に存在しても、そのまま active になるわけではありません。runtime が使う集合は次で決まります。

- `live.plugins.allowlist`
  runtime selection の候補に入れる plugin id の集合です。
- `live.profiles.auth`
  Java Edition 側で使う auth profile です。
- `live.profiles.bedrock_auth`
  Bedrock を有効化したときに使う auth profile です。
- `live.profiles.default_gameplay`
  adapter ごとの明示 map が無いときの既定 gameplay profile です。
- `live.profiles.gameplay_map`
  adapter ごとに gameplay profile を上書きします。
- `live.admin.surfaces.<instance>`
  0 個以上の admin surface instance を有効化します。`profile` は surface plugin profile、`config` は plugin-owned config path です。
- `static.bootstrap.storage_profile`
  storage profile です。`static` なので restart-required です。

JE online auth や Bedrock XBL を有効化したいときは allowlist と profile selection の両方を揃えます。

- JE online auth
  `static.bootstrap.online_mode = true`
  `live.profiles.auth = "mojang-online-v1"`
  allowlist に `auth-mojang-online` を追加
- Bedrock XBL
  `live.profiles.bedrock_auth = "bedrock-xbl-v1"`
  allowlist に `auth-bedrock-xbl` を追加

## 典型シナリオ別の設定例

### オフライン既定

repo 同梱の sample は、JE offline auth と Bedrock offline auth を前提にした最小構成です。

```toml
[static.bootstrap]
online_mode = false
storage_profile = "je-anvil-1_7_10"

[live.profiles]
auth = "offline-v1"
bedrock_auth = "bedrock-offline-v1"
default_gameplay = "canonical"
```

`runtime/server.toml.example` はこの前提で書かれています。まずローカルで起動したいときは、この形を起点に必要な allowlist や gameplay map を調整するのが安全です。

### JE online mode

変更点だけ抜粋します。

```toml
[static.bootstrap]
online_mode = true

[live.profiles]
auth = "mojang-online-v1"
```

さらに次を揃えます。

- `live.plugins.allowlist` に `auth-mojang-online` を追加する
- packaged plugin を作り直すために `cargo run -p xtask -- package-plugins` を再実行する

### Bedrock XBL

変更点だけ抜粋します。

```toml
[live.profiles]
bedrock_auth = "bedrock-xbl-v1"
```

さらに次を揃えます。

- `live.plugins.allowlist` に `auth-bedrock-xbl` を追加する
- `live.topology.be_enabled = true` と `enabled_bedrock_adapters` が想定どおり残っていることを確認する

### gRPC admin surface を有効にする

server 側の config では surface selection と principal permission を定義し、plugin-owned config 側で bind address と token file を定義します。

`runtime/server.toml` の例:

```toml
[static.admin.principals.ops]
permissions = [
  "status",
  "sessions",
  "reload-runtime",
  "shutdown",
]

[live.admin.surfaces.grpc]
profile = "grpc-v1"
config = "admin-grpc.toml"
```

`runtime/admin-grpc.toml` の例:

```toml
bind_addr = "127.0.0.1:50051"
allow_non_loopback = false

[principals.ops]
token_file = "admin/ops.token"
```

さらに次を揃えます。

- `live.plugins.allowlist` に `admin-grpc` が入っていることを確認し、無ければ追加する
- `config = "admin-grpc.toml"` は `runtime/server.toml` 基準で relative 解決されることを前提に置く
- `token_file = "admin/ops.token"` は `runtime/admin-grpc.toml` 基準で relative 解決されることを前提に置く
- `upgrade runtime executable <path>` も使いたい principal には `"upgrade-runtime"` permission を追加する

## `reload` mode 選択早見表

| 変更内容 | 選ぶ操作 | 理由 |
| --- | --- | --- |
| 同じ selection のまま shared library だけ差し替えたい | `reload runtime artifacts` | active selection を固定したまま artifact だけを再読込するため |
| port、bind address、MOTD、adapter 有効化、drain を変えたい | `reload runtime topology` | listener / routing generation の切り替え対象だから |
| `level_name`、`game_mode`、`difficulty`、`view_distance`、`max_players` を反映したい | `reload runtime core` | core へ投影される config と live state migration の対象だから |
| allowlist、profile selection、admin surface、buffer limits、failure policy を変えたい | `reload runtime full` | selection / topology / core をまとめて再評価する必要があるから |
| `online_mode`、`level_type`、`world_dir`、`storage_profile`、`static.plugins.*` を変えたい | process restart | restart-required のため reload では反映しないから |

## 手動 `reload` の使い分け

| mode | 何を切り替えるか | 主に反映される差分 |
| --- | --- | --- |
| `reload runtime artifacts` | active selection を固定したまま plugin artifact だけを差し替える | shared library の更新 |
| `reload runtime topology` | listener / routing generation を切り替える | `live.network.*`、`live.topology.*` |
| `reload runtime core` | selection / topology を維持したまま `ServerCore` を migration する | core に投影される config 差分 |
| `reload runtime full` | selection / topology / core をまとめて再評価する | allowlist、profiles、admin、network、topology、core |

### `reload runtime artifacts`

active selection を固定したまま、managed plugin の artifact 差分だけを見て reload します。

見ないもの:

- allowlist の変更
- auth / gameplay / admin surface selection の変更
- `live.network.*`
- `live.topology.*`
- `live.plugins.buffer_limits.*`
- `live.plugins.failure_policy.*`
- admin principal の permission 変更
- surface plugin config path の変更

「同じ selection / topology / core のまま、新しい shared library だけを差し替えたい」ときの操作です。

### `reload runtime topology`

最新 config の `network` と `topology` を反映します。`max_players` は一覧表示と新規ログインの受付上限に同時に適用します。接続中のプレイヤーは継続できます。 plugin selection、profile、buffer limit、failure policy、admin principal map、プレイ中の状態は維持します。

主に反映される key:

- `live.network.server_ip`
- `live.network.server_port`
- `live.network.motd`
- `live.network.max_players`
- `live.topology.be_enabled`
- `live.topology.default_adapter`
- `live.topology.enabled_adapters`
- `live.topology.default_bedrock_adapter`
- `live.topology.enabled_bedrock_adapters`
- `live.topology.reload_watch`
- `live.topology.drain_grace_secs`

reload 後は新規接続が新 generation に入り、旧 generation の session は `drain_grace_secs` のあいだ継続します。

`server_port = 0` はポート番号の自動割当です。Bedrock の追加や bind address の変更で TCP/UDP の組を新しく確保する場合、両方が使用できる同一ポートを freeze 前に割り当てるため、status に表示される接続先ポートが変わることがあります。確立済みの TCP stream は session が保持します。固定番号を指定した場合は別のポートへ暗黙に切り替えず、bind できなければ commit 前に失敗します。

### `reload runtime core`

最新 config を読み、`ServerCore` 向けに投影される差分だけを反映しつつ core migration を行います。selection / topology / admin surface は変えません。

期待する性質:

- play 中の接続は切れない
- `player_id` / `entity_id` は維持される
- open window、`cursor`、keepalive、dropped item、active mining、view/chunk state を維持する
- `LoginAccepted` は再送しない

主に反映される key:

- `static.bootstrap.level_name`
- `static.bootstrap.game_mode`
- `static.bootstrap.difficulty`
- `static.bootstrap.view_distance`
- `live.network.max_players`

反映しないもの:

- `static.bootstrap.online_mode`
- `static.bootstrap.level_type`
- `static.bootstrap.world_dir`
- `static.bootstrap.storage_profile`
- `static.plugins.*`
- `live.network.server_ip`
- `live.network.server_port`
- `live.network.motd`
- `live.topology.*`
- `live.plugins.*`
- `live.profiles.*`
- `static.admin.principals.*`
- `live.admin.surfaces.*`

つまり `reload runtime core` は「core-only swap」ではなく、「config 再読込 + core config への投影 + live state migration」です。

### `reload runtime full`

最新 config を読み、restart-required な差分が無いことを確認したうえで runtime selection、topology generation、core migration をまとめて再評価します。

反映対象:

- allowlist
- auth / bedrock auth / gameplay / admin surface selection
- buffer limits
- `failure policy`
- admin principal の permission
- `static.bootstrap.level_name`
- `static.bootstrap.game_mode`
- `static.bootstrap.difficulty`
- `static.bootstrap.view_distance`
- `live.network.max_players`
- `live.network.*`
- `live.topology.*`
- core runtime state migration

`full` は単なる config reload ではなく、artifact / topology / core をひとまとめにした reload mode です。途中で core migration が失敗した場合は、selection / topology も commit しません。

## cutover report と停止時間 budget

reload / executable upgrade の response と `status` の `last_cutover` は、同じ machine-readable `CutoverReport` を返します。operation、reload mode、Java/Bedrock の接続構成、session count、`stage_us`、`prepare_us`、`freeze_us`、`resume_us`、outcome、epoch revision を確認できます。

`freeze_us` は data plane と accept dispatch が止まった区間です。plugin load、candidate build、child boot、pre-copy は含まず、gate close 後の final delta、commit IPC、abort、listener resume は含みます。

| operation | 目標 p50 | 許容 p95 | CI hard limit |
| --- | ---: | ---: | ---: |
| 通常 reload | 50 ms | 100 ms | 200 ms |
| executable upgrade | 100 ms | 250 ms | 500 ms |

この基準は 1000 Java、1000 Bedrock、Java 500 + Bedrock 500 の各構成に適用します。目標超過は warning、p95 超過は scheduled/release acceptance failure、hard limit 超過は performance job failure です。運用時に遅延を調査するときは process 全体の command duration と `freeze_us` を混同せず、`stage_us` / `prepare_us` / `resume_us` を分けて確認してください。

## watch `reload`

`live.plugins.reload_watch = true` または `live.topology.reload_watch = true` が有効な場合、runtime loop は定期的に config source を読み直し、`reload runtime full` 相当の処理を試みます。

watch `reload` の重要な点は次の 2 つです。

- artifact 差分だけではなく selection / topology / core migration をまとめて再評価します。
- loaded config か active config のどちらかで watch flag が有効なら、次回の watch tick が継続されます。

custom boot path で reload host を持たない supervisor を作る場合、watch flag は使えません。`server-bootstrap` から通常起動する限りは reload-capable な boot になります。

## `failure policy`

kind ごとの既定値は次です。

- `protocol = quarantine`
- `gameplay = quarantine`
- `storage = fail-fast`
- `auth = skip`
- `admin_surface = skip`

許可される action は kind ごとに違います。

- protocol / gameplay / admin-surface
  `quarantine` / `skip` / `fail-fast`
- storage / auth
  `skip` / `fail-fast`

運用上の読み方:

- `skip`
  壊れた候補だけ見送り、旧世代を維持します。
- `quarantine`
  壊れた artifact や active plugin を隔離し、同じ失敗を繰り返しにくくします。
- `fail-fast`
  runtime 全体の重大障害として扱い、graceful stop へ入ります。

`core` migration failure は plugin 種別ごとの `failure policy` ではなく rollback-first の `runtime` policy で扱います。通常の candidate failure では旧 core を維持し、rollback 不可能な不整合だけを fail-fast 条件とします。

## admin surface

### console surface

`[live.admin.surfaces.console]` のように `console-v1` surface を有効化すると、console surface plugin が stdio resource を取得して line-oriented operator loop を起動します。command の parse / render は plugin-owned です。

sample の `console-v1` surface で使える command は次です。

- `help`
- `status`
- `sessions`
- `reload runtime artifacts`
- `reload runtime topology`
- `reload runtime core`
- `reload runtime full`
- `upgrade runtime executable <path>`
- `shutdown`

permission は `static.admin.principals."console:<instance>"` で制御します。`console` instance なら principal id は `console:console` です。

`upgrade runtime executable <path>` を実行するには、その principal に `upgrade-runtime` permission が必要です。sample の `console:console` permission は既定では `status` / `sessions` / `reload-runtime` / `shutdown` だけなので、実行したい場合は明示的に追加してください。

### gRPC surface

`[live.admin.surfaces.<instance>]` で `profile = "grpc-v1"` を指定すると、gRPC admin surface plugin が unary gRPC control plane を起動します。host が理解するのは surface profile と opaque config path だけで、token file や bind policy は plugin-owned surface config に閉じます。

- transport は plaintext h2 のみです。
- bind policy は plugin-owned config の `bind_addr` / `allow_non_loopback` で決まります。
- `static.admin.principals.<id>` が host 側 permission policy です。
- `principals.<id>.token_file` は gRPC surface の設定ファイル基準で relative 解決されます。
- token は trim した結果が non-empty である必要があります。
- principal 間で同じ token を使うことはできません。
- TLS と public exposure は reverse proxy / ingress 側で扱う前提です。

`reload runtime full` 後は admin surface selection、surface config path、principal permission が次の request から新設定へ切り替わります。

## `upgrade runtime executable <path>`

この command は reload ではなく、`server-bootstrap` process 自体を別の executable へ切り替えるための operator surface です。new binary を child process として起動し、listener と live session を引き継いで cutover します。

前提:

- 実行 principal に `upgrade-runtime` permission がある
- `<path>` が実行可能な `server-bootstrap` binary を指している
- child process から見ても active config と packaged plugin が解決できる
- parent と child が共通の `RuntimeTransferProtocolV1` を扱える
- parent と child で active plugin artifact hash が一致する

使いどころ:

- binary 自体を差し替えたい
- plugin artifact だけではなく process image も更新したい
- `reload runtime ...` では扱えない executable 更新を止めずに反映したい

挙動の目安:

- child が commit authority を受け取る前に失敗した場合は rollback され、現在の process が Java/TCP と Bedrock/UDP session を継続します。
- command が成功すると、TCP/UDP listener、live session、admin surface は child 側へ切り替わります。Linux と Windows の両方で Bedrock session を transfer 対象に含みます。
- `Commit` 後に結果が不明な場合、parent は勝手に listener/session を再開しません。同じ transfer identity の status を照会し、解消不能なら split-brain を避けるため fail closed になります。
- `status` の active upgrade phase と、成功後の `last_cutover` を使って stage / prepare / freeze を区別できます。

## stdin EOF と終了条件

console surface の stdin EOF は、その console surface の入力 loop を閉じるだけです。server process 自体は継続し、surface 0 件の headless 状態も許可されます。

- stdin EOF
  console surface の入力 loop だけが終了します。
- `Ctrl-C`
  常に shutdown を要求します。

## 失敗時の確認項目

- `cargo run -p revy-server` が `runtime/server.toml` 不在で失敗していないか
- allowlist と `live.profiles.*` が同じ plugin/profile を指しているか
- `runtime/plugins/<plugin-id>/plugin.toml` が package 後に存在するか
- gRPC surface の `config` path と `token_file` path がそれぞれ別の基準 directory で解決されることを見落としていないか
- restart-required な差分を `reload runtime ...` で反映しようとしていないか

日常運用のチェックリストと具体的な切り分け手順は [`operational-playbook.md`](operational-playbook.md) を参照してください。

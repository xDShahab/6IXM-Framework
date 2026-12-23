# 6M Framework — فریم‌ورک سرور رول‌پلی GTA VI (فاز ۰ تا ۳: هسته شبکه + Resource سرور و کلاینت + RP نمونه + استقرار)

فریم‌ورک متن‌باز ساخت و توسعه سرور رول‌پلی GTA VI به سبک EssentialMode/FiveM: سرور UDP، موتور Resource با Lua 5.4 (سمت سرور و کلاینت)، statebag، پروتکل و ابزارهای تست. این پوشه یک Cargo workspace مستقل است و کنار پوشه‌های `../launcher` (لانچر ویندوز)، `../site` (سایت React) و `../plugin` (پلاگین داخل بازی) قرار می‌گیرد. هدف: کار روی نسخه‌های PC غیررسمی (زیر larp/LarpCity، VODKA، VIctory، Darner، ...) از طریق ViceHook.

## وضعیت

| بخش | مسیر | وضعیت |
|---|---|---|
| پروتکل باینری + ساعت مشترک + ریاضی درون‌یابی + رویداد مطمئن + statebag (`no_std`، بدون وابستگی) | `crates/proto` | ✅ ۹ تست واحد |
| هسته کلاینت (UDP، هندشیک، PING/PONG، بافر اسنپ‌شات، درون‌یابی، صف رویداد و statebag) | `crates/client-core` | ✅ |
| سرور UDP (tokio، تیک ۲۰Hz، Culling شعاعی، حداکثر ۶۴ بازیکن، پمپ منابع) | `crates/server` | ✅ |
| موتور Resource سمت سرور (fxmanifest + Lua 5.4 سندباکس، رویدادهای مطمئن، exports، statebag دوطرفه، تایمر، فایل، lifecycle) | `crates/resources` | ✅ ۲۰ تست (۷ واحد + ۱۳ یکپارچه/e2e روی UDP واقعی، شامل چرخه کامل ریسورس RP) |
| موتور Resource سمت کلاینت (اسکریپت‌های client، `CreateThread`/`Wait`، رویدادهای شبکه، exports، statebag دوطرفه، تایمر، فایل) | `crates/client-resources` | ✅ ۱۴ تست یکپارچه (شامل e2e: کلاینت Lua → سرور Lua → کلاینت Lua و replicate شدن statebag روی UDP واقعی) |
| ریسورس RP نمونه (شغل، حقوق با cooldown، پول نقد/بانک، انتقال، فروشگاه با وزن/ظرفیت، اینونتوری، ذخیره پروفایل) | `examples/resources/rp` | ✅ در تست یکپارچه (شامل restart موتور و بازیابی پروفایل) |
| ربات تست بدون گرافیک (`vicebot`) + تست‌های e2e | `crates/bot` | ✅ ۴ تست e2e |
| پلاگین بازی GTA VI برای ViceHook (رندر بازیکنان + runtime اسکریپت کلاینت + چت HUD) | `../plugin/` | ✅ type-check با استاب ViceHook روی مک؛ ⏳ build واقعی ویندوز و تست داخل بازی انجام نشده |
| فایل‌های استقرار (Docker، Docker Compose، systemd، Pterodactyl egg) | `deploy/` | ✅ نوشته شده؛ ⏳ اینجا اجرا/تست نشده |

لانچر ویندوز در `../launcher` (۲۳ تست) و سایت React در `../site` قرار دارد.

## اجرا و تست (روی همین مک)

پیش‌نیاز: Rust (`~/.cargo/bin` در PATH). همه دستورهای این بخش از داخل پوشه `framework/` اجرا می‌شوند.

```sh
cd framework
export PATH="$HOME/.cargo/bin:$PATH"

# همه تست‌های فریم‌ورک (۵۰ تست: ۹ پروتکل + ۷ واحد و ۱۳ یکپارچه منابع سرور + ۱۴ منابع کلاینت + ۴ e2e ربات)
cargo test --workspace

# دمو: سرور + ۳ ربات
cargo run -p vice-net-server -- --bind 127.0.0.1:7777 &
cargo run -p vice-net-bot    -- --server 127.0.0.1:7777 --clients 3 --duration 4 --spacing 30

# دمو با اسکریپت Lua (ریسورس نمونه chat در examples/resources)
cargo run -p vice-net-server -- --bind 127.0.0.1:7777 --resources examples/resources
```

خروجی نمونه این مک (سه ربات، سه ثانیه اندازه‌گیری):

```
bot     id     connect    ping offset snapshots     moves  avg_err  p95_err  max_err  seen
bot-0   #3     9ms         5ms  373ms        80        77   0.044m   0.075m   0.093m  #1,#2
bot-1   #1     9ms         5ms  373ms        80        78   0.044m   0.076m   0.095m  #2,#3
bot-2   #2     9ms         5ms  372ms        80        77   0.042m   0.075m   0.084m  #1,#3
PASS: all 3 bot(s) connected and rendered the others' interpolated poses
```

گزینه‌های `vice-server`: `--bind`, `--tick-hz`, `--cull-radius` (متر، پیش‌فرض ۱۵۰)، `--max-players`, `--resources <DIR>` (پوشه ریسورس‌ها)، `--protect-state <KEYS>` (کلیدهای statebag محافظت‌شده، با کاما جدا؛ پسوند `*` = پیشوند؛ کلیدهای با `_` ابتدایی همیشه محافظت‌شده‌اند)، `--quiet`.
وقتی `--resources` ست است، کنسول stdin سرور این دستورها را می‌پذیرد: `start <name>`، `stop <name>`، `restart <name>`، `help`.
گزینه‌های `vicebot`: `--clients`, `--duration`, `--settle`, `--spacing`, `--radius`, `--speed`، `--server`.

## پروتکل (v1، UDP، little-endian)

هر دیتاگرام: `magic "VN"` + `type: u8` + بدنه. حداکثر ۱۲۰۰ بایت (MTU).

| نوع | جهت | محتوا |
|---|---|---|
| HELLO (1) | C→S | version u16, nonce u32, name(≤24 بایت) |
| WELCOME (2) | S→C | player_id u16, nonce, tick_hz, snapshots_hz, delay_ms, cull_radius_m, server_ms |
| REFUSE (3) | S→C | code (ServerFull/VersionMismatch/BadName/Banned), دلیل |
| PING (4) / PONG (5) | C↔S | seq, client_ms / + server_ms → تخمین آفست ساعت با بهترین RTT از ۸ نمونه |
| MOVE (6) | C→S | seq u32, sample_ms, Pose |
| SNAPSHOT (7) | S→C | server_ms, seq, count, entries: (player_id u16, Pose)×N |
| BYE (8) | هر دو | code |
| EVENT (9) | هر دو | id u32, name(≤48), payload(≤1000) — رویداد مطمئن؛ فرستنده هر ~۲۰۰–۲۵۰ms تا دریافت ACK دوباره می‌فرستد |
| EVENT_ACK (10) | هر دو | id u32 — گیرنده idهای تکراری را هم ACK می‌کند و فقط یک بار تحویل می‌دهد (پنجره dedupe) |
| STATE (11) | S→C و C→S | bag u8 (0=global, 1=player), target u16 (player id برای bag=1), flags u8 (bit0=delete), key(≤48), value(≤1000 بایت کدک‌شده). کلاینت فقط می‌تواند bag=1 برای بازیکن خودش بفرستد؛ سرور target را با id واقعی بازیکن جایگزین می‌کند و bag=0 را نادیده می‌گیرد. |
| STATE_ACK (12) | S→C | bag u8, owner u16, flags u8 (bit0=rejected), key — تأیید دریافت STATE بازیکن؛ `rejected` یعنی کلید محافظت‌شده بود و سرور آن را نپذیرفت |
| STATE_SYNC (13) | S→C | phase u8 (0=START, 1=END), id u32 — آغاز/پایان جایگزینی اتمیک state؛ کلاینت STATEهای بین این دو را بافر می‌کند و در END با id یکسان کل snapshot را جایگزین می‌کند |
| STATE_REQUEST (14) | C→S | خالی — درخواست resync کامل state (سرور با START + replay همه stateها + END پاسخ می‌دهد) |

`Pose` = ۳۳ بایت: pos(3×f32) + vel(3×f32) + heading(f32) + flags(u8: sprint/jump/fall/crouch/vehicle/swim/climb).

منطق کلاینت:
- MOVE هر ۵۰ms (۲۰Hz)؛ PING هر ۱ ثانیه؛ HELLO هر ۵۰۰ms تا WELCOME.
- زمان رندر = زمان تخمینی سرور − ۱۲۰ms؛ درون‌یابی خطی بین دو نمونه (heading با کوتاه‌ترین مسیر)، اکسترپولیشن با سرعت تا ۲۵۰ms، پرش بیش از ۳۰ متر = تله‌پورت (Snap).
- سرور برای هر بازیکن فقط بازیکنان داخل شعاع Culling را در اسنپ‌شات می‌گذارد؛ بازیکن بی‌خبر ۵ ثانیه = حذف؛ بازیکن با `sample_ms` قدیمی‌تر از آخرین نمونه نادیده گرفته می‌شود.
- رویدادها/statebagهای اسکریپتی از کانال مطمئن روی همان UDP عبور می‌کنند: هر رویداد تا وقتی ACK نگیرد تکرار می‌شود (client-core و سرور هر دو صف pending + dedupe دارند)؛ changeهای statebag فوراً broadcast می‌شوند و به بازیکن تازه‌وارد کل state فعلی (global + همه‌ی بازیکنان) replay می‌شود. مقادیر statebag با همان کدک آرگومان‌ها (Nil/Bool/Int/Float/String/Array/Map) کد می‌شوند.
- نوشتن statebag از سمت کلاینت مطمئن است: `NetClient::send_state` هر ~۲۰۰ms تا دریافت `STATE_ACK` دوباره می‌فرستد (سقف ۵۰۰۰ms؛ نوشتن جدید روی همان کلید جای قبلی را می‌گیرد). کلیدهای محافظت‌شده با `rejected=true` برمی‌گردند و کلاینت مقدار خوش‌بینانه‌ی محلی را دور می‌ریزد (`take_state_rejections`). کلاینت بعد از اتصال و سپس هر ۱۰ ثانیه `STATE_REQUEST` می‌فرستد و snapshot را اتمیک جایگزین می‌کند.

## پلاگین بازی (ویندوز، روی هر لایه‌ای که ViceHook را لود کند)

`../plugin/` یک پلاگین Rust برای [ViceHook](https://github.com/0x000NULL/vicehook) (v0.29.1، MIT) است. همان `.asi` روی larp/LarpCity، VODKA، VIctory و فورک‌ها، Darner و ... کار می‌کند چون فقط با ABI وایس‌هوک و یک سوکت UDP معمولی حرف می‌زند.

ساخت روی ویندوز (PowerShell):

```powershell
cd ../plugin
.\build.ps1     # خروجی: target\x86_64-pc-windows-msvc\release\vice-net.asi
```

نصب: فایل `ViceHook.dll` (از ریلیز رسمی ViceHook) و `vice-net.asi` را در پوشه `mods` لایه‌ی اجرا کپی کنید:

| لایه | پوشه mods |
|---|---|
| VIctory و فورک‌ها | `%LOCALAPPDATA%\victory\mods` یا `%VICTORY_HOME%\mods` |
| Darner | `%DARNER_HOME%\mods` یا `%LOCALAPPDATA%\darner\mods` |
| larp / LarpCity | `mods` کنار `larp.exe` یا `%LOCALAPPDATA%\larp\mods` |
| VODKA | `%LARP_MODS_DIR%` یا `%LOCALAPPDATA%\VODKA\mods` یا `mods` کنار `vodka.exe` |

تنظیمات پلاگین از متغیرهای محیطی:

```powershell
$env:VICERP_SERVER = "127.0.0.1:7777"
$env:VICERP_NAME = "ali"
$env:VICERP_PED_MODEL = "mp_m_freemode_01"   # مدل پد بازیکنان ریموت (در تست داخل بازی تنظیم شود)
$env:VICERP_RESOURCES = "C:\path\to\resources"   # اختیاری: پوشه ریسورس‌ها برای اجرای اسکریپت‌های client
```

رفتار پلاگین: خواندن مکان/زاویه/سرعت بازیکن محلی هر فریم → ارسال ۲۰Hz؛ برای هر بازیکن ریموت داخل شعاع، پد اسپاون (`sys::spawnPed`) و هر فریم `SET_ENTITY_COORDS/HEADING` روی ژست درون‌یابی‌شده؛ قطع اتصال = حذف پدها و تلاش مجدد هر ۳ ثانیه؛ اورلی وضعیت گوشه بالا-چپ با کلید `F9` خاموش/روشن می‌شود. اگر `VICERP_RESOURCES` ست باشد، runtime اسکریپت کلاینت (فاز ۲ب) لود می‌شود، هر فریم statebag و رویدادهای سرور به اسکریپت‌ها می‌رسند و `chat:message` به‌صورت ۶ خط آخر چت در پایین-چپ صفحه کشیده می‌شود. لاگ‌ها در `ViceHook.log`.

هنوز داخل بازی تست نشده: نام مدل پد مناسب بیلد ۱.۰.۲.۱، رفتار فیزیک پدهای ریموت (Freeze/NoOffset)، و کلیدها. برای تست offline خود پلاگین بدون بازی، شبیه‌ساز `vhsim` در SDK وایس‌هوک هست (فقط ویندوز).

## سیستم Resource (فاز ۲)

کریت `crates/resources` (کتابخانه `vice_resources`, باینری ندارد) موتور اسکریپت سمت سرور به سبک FiveM است:

- **چیدمان**: `<resources>/<name>/fxmanifest.lua` (یا `__resource.lua`) + اسکریپت‌ها. هنگام استارت سرور همه پوشه‌های دارای manifest به ترتیب الفبا start می‌شوند؛ خطای یک ریسورس بقیه را متوقف نمی‌کند (status=`Error` با پیام خطا و همه handler/export/timerهای همان ریسورس purge می‌شوند).
- **manifest**: در یک Lua خالی با DSL پنجمی ارزیابی می‌شود: `fx_version` (الزامی), `game`/`games`, `lua54`, `author`, `version`, `description`, `ui_page`, `shared_script(s)`, `server_script(s)`, `client_script(s)`, `file(s)`, `dependency/dependencies`. glob در نام فایل (`server/*.lua`) پشتیبانی می‌شود؛ `dependency` باعث start شدن وابستگی‌ها قبل از ریسورس می‌شود. کلیدهای metadata رایج (`repository`, `data_file`, `provide`, ...) نادیده گرفته می‌شوند.
- **اجرای Lua**: هر ریسورس یک `Lua 5.4` مستقل (mlua، vendored) با کتابخانه‌های TABLE/STRING/MATH/UTF8/COROUTINE دارد؛ `dofile`/`loadfile` حذف شده‌اند. آرگومان/خروجی بین stateها از طریق کدک خنثی منتقل می‌شود؛ `exports` فقط روی رشته/عدد/bool/جدول‌ها کار می‌کند (نه function/userdata).
- **API سرور**: `RegisterNetEvent(name[, cb])`، `AddEventHandler`، `TriggerEvent`، `TriggerClientEvent(name, target(-1|id), ...)`، `exports('name', fn)` و `exports:name(...)` / `exports.res:name(...)`، `GetCurrentResourceName`، `IsDuplicityVersion` (true)، `GetGameTimer`، `GetResourceState`، `GetResourcePath`، `GetPlayers`، `GetPlayerName`، `DropPlayer`، `Player(id).state`، `GlobalState`، `AddStateBagChangeHandler(keyFilter, bagFilter, cb)` (آرگومان‌ها: `bagName`, `key`, `value`, `reserved`, `replicated`؛ bagName = `"global"` یا `"player:<id>"`), `LoadResourceFile`/`SaveResourceFile` (با مسدودسازی path traversal)، `SetTimeout`/`SetInterval`/`ClearTimeout`/`ClearInterval`، `print` (لاگ با پیشوند `[resource]`).
- **رفتار مثل FiveM**: در handlerها `source` یک متغیر گلوبال است (نه آرگومان اول). رویدادهای built-in سرور: `playerJoining` (آرگ: `name`)، `playerDropped` (آرگ: `reason`)، `onResourceStart`/`onResourceStop` (آرگ: `name`). `playerJoining` قبل از پیوستن بازیکن به دنیا اجرا می‌شود و statebagهای global/player را می‌تواند ست کند؛ تغییرات از طریق outbox به سرور می‌رسند.
- **ایمنی**: عمق تودرتوی رویداد/export/handler تغییر state حداکثر ۳۲ (`MAX_TRIGGER_DEPTH`)، length-چک نام رویداد/کلید/مقدار (رویداد ۴۸/۱۰۰۰، state ۴۸/۱۰۰۰)، سقف pending رویداد سرور ۴۰۹۶، کدک با سقف عمق ۸. خطای اسکریپت فقط همان handler را log می‌کند و سرور را نمی‌خواباند.
- **اتصال به سرور**: سرور یک thread جدا (`ResourceHost`) دارد؛ بعد از هر دیتاگرام و هر تیک ۲۰Hz دستورهای `Tick`/`ClientEvent`/`PlayerJoined`/`PlayerLeft` را می‌فرستد و outbox (`Log`, `ClientEvent`, `State`, `DropPlayer`) را روی سوکت اعمال می‌کند. `--tick-hz` سرور سرعت snapshot و retransmit رویدادها را تعیین می‌کند.

نمونه (`examples/resources/chat`): چت ساده با `chat:send`/`chat:message`، ست کردن `Player(source).state.role` و `GlobalState.lastJoiner` هنگام join. اجرا: `cargo run -p vice-net-server -- --resources examples/resources`.

محدودیت‌های فعلی فاز ۲ (موارد رفع‌شده در فاز ۳ پایین‌تر توضیح داده شده‌اند):
- اسکریپت‌های **client** در سرور اجرا نمی‌شوند؛ این کار در runtime کلاینت (بخش فاز ۲ب) داخل پلاگین انجام می‌شود.
- NUI/WebView2 پیاده‌سازی نشده (`ui_page` فقط parse می‌شود).
- `cargo check --target x86_64-pc-windows-msvc` برای کریت‌های پروتکل/کلاینت/سرور/ربات سبز است؛ `vice-net-resources` و `vice-net-client-resources` (mlua vendored) روی این مک برای ویندوز کراس‌کامپایل نیاز به کامپایلر C ویندوز دارند (روی خود ویندوز مشکلی نیست). اجرای واقعی اسکریپت‌ها روی ویندوز تست نشده است.

## سیستم Resource سمت کلاینت (فاز ۲ب)

کریت `crates/client-resources` (کتابخانه `vice_client_resources`) همان موتور Resource را برای سمت کلاینت در داخل پلاگین اجرا می‌کند:

- **بارگذاری**: `ClientRuntime::load_all()` همه پوشه‌های دارای manifest را استارت می‌کند و فقط `shared_script(s)` + `client_script(s)` را اجرا می‌کند (اسکریپت‌های server نادیده گرفته می‌شوند)؛ هر ریسورس Lua 5.4 سندباکس مستقل با همان کدک خنثی و همان قواعد خطا/ایزولاسیون/restart سمت سرور دارد.
- **Thread و تایمر**: `CreateThread(fn)` / `Citizen.CreateThread` بر پایه coroutine؛ `Wait(ms)` / `Citizen.Wait(ms)` (بدون آرگومان = 0) اجرای thread را تا زمان مقرر عقب می‌اندازد. تایمرهای `SetTimeout`/`SetInterval`/`ClearTimeout`/`ClearInterval` هم هستند. هر تیک حداکثر ۵۱۲ resume انجام می‌شود (thread با `while true do Wait(0) end` کل زمان فریم را نمی‌خورد؛ سقف ‎۶۰ ثانیه‌ای برای هر Wait). خطای یک thread فقط log می‌شود و thread حذف می‌شود.
- **API کلاینت**: `RegisterNetEvent(name[, cb])` / `AddEventHandler` (رویداد سرور فقط برای رویدادهایی می‌رسد که در کلاینت `RegisterNetEvent` شده باشند)، `TriggerEvent` (محلی)، `TriggerServerEvent(name, ...)` (اعتبارسنجی نام/اندازه payload و صف خروجی)، `exports('name', fn)` و `exports:res:name(...)`، `GetCurrentResourceName`، `IsDuplicityVersion` (false)، `GetGameTimer`، `PlayerId()`، `LocalPlayer.source`، `LocalPlayer.state`، `Player(id).state`، `GlobalState`، `AddStateBagChangeHandler(keyFilter, bagFilter, cb)` (bagName `"global"` یا `"player:<id>"`؛ فیلتر کیسه با `*` انتهایی مثل `player:*` می‌تواند wildcard باشد)، `LoadResourceFile` (مسیریابی sandbox‌شده)، `print` (لاگ با پیشوند `[resource]`).
- **Statebagها (دوطرفه)**: `sync_state(global, players)` تفاوت نقشه‌های خام دریافتی از `NetClient` را diff می‌کند، کش را به‌روز می‌کند و handlerهای تغییر را صدا می‌زند (`bagName, key, value, reserved=0, replicated=true`)؛ مقدار حذف‌شده `nil` است. `GlobalState` و `Player(id).state` روی کلاینت فقط خواندنی‌اند. نوشتن در `LocalPlayer.state` (مقدار یا `nil` برای حذف) فوراً محلی خوانده می‌شود (overlay با tombstone برای حذف)، handler محلی را صدا می‌زند و یک `StateChange` در outbox می‌گذارد؛ پلاگین آن را با `NetClient::send_state` می‌فرستد (STATE با bag=player، با retransmit تا `STATE_ACK`). سرور فقط STATE با bag=player را از بازیکن می‌پذیرد (GlobalState سمت سرور می‌ماند)، کلید محافظت‌شده را با `STATE_ACK rejected=true` رد می‌کند، کلید و مقدار را با کدک اعتبارسنجی می‌کند، `Runtime::client_state` مقدار را در `Player(id).state` می‌نویسد، handlerهای `AddStateBagChangeHandler` سرور را صدا می‌زند و تغییر را برای همه broadcast می‌کند (نوشتن‌های بی‌تغییر نادیده گرفته می‌شوند؛ مقدار بد log و رد می‌شود). echo سرور به کلاینت نویسنده overlay را پاک می‌کند بدون اینکه handler دوباره اجرا شود؛ اگر سرور مقدار را override کرده باشد handler با مقدار جدید اجرا می‌شود. برای بازیکن تازه‌وارد هم replay می‌شود. اگر نوشتن رد شود، پلاگین `rt.state_rejected(key)` را صدا می‌زند تا overlay محلی حذف و مقدار معتبر سرور دوباره به handlerها اعلام شود.
- **lifecycle از سمت سرور**: وقتی سرور ریسورسی را start/stop/restart می‌کند، رویداد `vice:resource:start|stop|restart` (با نام ریسورس) برای کلاینت‌ها فرستاده می‌شود و runtime کلاینت همان ریسورس را start/stop/restart می‌کند (و `onClientResourceStart`/`onClientResourceStop` را صدا می‌زند).
- **اتصال در پلاگین**: اگر `VICERP_RESOURCES` ست باشد، پلاگین قبل از حلقه runtime را می‌سازد و لود می‌کند؛ هر فریم بعد از `net.tick()` بازیکن محلی و statebagها sync می‌شوند، رویدادهای دریافتی (`take_events`) به `server_event` می‌روند (از جمله `chat:message` که در HUD کشیده می‌شود)، `tick(elapsed_ms)` اجرا می‌شود و outbox تخلیه می‌شود (`Log` → `ViceHook.log` با پیشوند `vice-net[resource]`، `TriggerServerEvent` → `net.send_event`، `StateChange` → `net.send_state` وقتی متصل است؛ در غیر این صورت صف موقت تا ۶۴ مورد و آخرین مقدار هر کلید جایگزین قبلی می‌شود). قطع اتصال = پاک شدن state کلاینت و بازگشت به overlay محلی.
- **نمونه**: `examples/resources/chat/client/main.lua` (چاپ پیام‌های `chat:message`، `onClientResourceStart`، گوش دادن به تغییر `role`، و یک thread با `Wait(1000)` که `LocalPlayer.state.ready = true` را ست می‌کند و نقش/نام سرور را از statebagها می‌خواند)؛ سرور هم با `AddStateBagChangeHandler` تغییرات statebag را log می‌کند. اجرا با لانچر: `config set resources-dir examples/resources` یا `play … --resources examples/resources`.
- **تست‌ها**: `cargo test -p vice-net-client-resources` (۱۴ تست: فقط shared+client اجرا شدن، اجبار `RegisterNetEvent` و decode آرگومان‌ها، کدک و محدودیت‌های `TriggerServerEvent`، `CreateThread`/`Wait`/تودرتویی/خطای thread/بودجه، تایمرها، exports و statebagها/فیلترها/حذف‌ها/overlay محلی، همگام‌سازی overlay محلی با echo/override سرور، lifecycle رویدادهای `vice:resource:*` و رد شدن state محافظت‌شده، ایزولاسیون و restart ریسورس خطادار، e2e کلاینت Lua ↔ سرور Lua، و e2e replicate شدن `LocalPlayer.state` از کلاینت A به سرور و کلاینت B با دو NetClient واقعی روی UDP).

محدودیت‌های فاز ۲ب (موارد رفع‌شده در فاز ۳ پایین‌تر توضیح داده شده‌اند):
- targeting گروه‌بندی خاص (به‌جز `-1` = همه و `id` مشخص) هنوز نیست.
- NUI/WebView2 و `SendNUIMessage` هنوز نیست؛ HUD چت فعلاً native draw است.
- `cargo check` واقعی پلاگین برای `x86_64-pc-windows-msvc` روی مک به‌خاطر raw-dylib وایس‌هوک و کامپایل C لوآی vendored ممکن نیست؛ کد پلاگین روی مک در برابر یک استاب از API وایس‌هوک type-check شده و build واقعی باید روی ویندوز انجام شود.

## فاز ۳: lifecycle، مجوز statebag، resync، RP نمونه، استقرار و سایت

### lifecycle ریسورس
- **سمت سرور**: `Runtime::start_resource` / `stop_resource` / `restart_resource` (restart = stop سپس start، با حفظ ترتیب وابستگی‌ها؛ خطای start در لاگ می‌آید). در Lua سرور `StartResource` / `StopResource` / `RestartResource` / `GetResources` اضافه شدند؛ درخواست‌های lifecycle داخل صف می‌مانند و در tick بعدی اعمال می‌شوند (تا handler در حال اجرا وسط کار قطع نشود). `onResourceStart` / `onResourceStop` برای همه ریسورس‌ها با آرگ نام ریسورس صدا زده می‌شوند.
- **کنسول و API**: کنسول stdin سرور (`start|stop|restart <name>`)، `handle.start_resource/stop_resource/restart_resource` در کتابخانه سرور و `ResourceSender` (کلون‌شدنی از `ResourceHost`) برای درخواست از داخل پروسه. خطای start/restart حتی در حالت quiet هم log می‌شود: `vice-resources: [name] start failed: ...`.
- **سمت کلاینت**: رویدادهای `vice:resource:start|stop|restart` (با نام ریسورس) به کلاینت‌ها می‌روند و runtime کلاینت همان ریسورس را start/stop/restart می‌کند.

### statebag: ack، resync و کلیدهای محافظت‌شده
- `--protect-state <KEYS>` در سرور: الگوهای جدا با کاما؛ `*` در انتها = پیشوند (مثل `job*`)، کلیدهای با `_` ابتدایی همیشه محافظت‌شده‌اند. نوشتن مستقیم کلاینت روی این کلیدها با `STATE_ACK rejected=true` رد می‌شود (اسکریپت سرور همچنان آزاد است آن‌ها را ست کند؛ مثلاً `job`/`cash`/`bank`/`inventory` ریسورس RP).
- `NetClient::send_state` هر ~۲۰۰ms تا دریافت `STATE_ACK` تکرار می‌کند و بعد از ۵۰۰۰ms صرف‌نظر می‌کند؛ نوشتن جدیدتر روی همان کلید جای نوشتن در صف را می‌گیرد. `take_state_rejections` کلیدهای ردشده را برمی‌گرداند (پلاگین log می‌کند و `state_rejected` را صدا می‌زند تا overlay خوش‌بینانه محلی حذف شود).
- `STATE_REQUEST` هر ۱۰ ثانیه (و اولین tick بعد از اتصال) فرستاده می‌شود؛ سرور با `ResyncState` → `StateSyncBegin` + replay کامل global/playerها + `StateSyncEnd` پاسخ می‌دهد. کلاینت STATEهای بین START/END را بافر می‌کند و در END با id یکسان کل snapshot را اتمیک جایگزین می‌کند.
- پلاگین هنوز فقط type-check شده؛ `../plugin/src/lib.rs:285` مسیر `take_state_rejections`/`state_rejected` را دارد ولی کامپایل واقعی روی ویندوز انجام نشده است.

### ریسورس نمونه RP (`examples/resources/rp`)
- فایل‌ها: `fxmanifest.lua`، `shared/config.lua` (شغل‌ها با حقوق، آیتم‌ها با وزن/قیمت، سقف‌ها)، `server/main.lua`، `client/main.lua`.
- هر بازیکن با ورود پروفایل می‌گیرد (پیش‌فرض: شغل `civilian`، `$500` نقد و `$2500` بانک) و از طریق statebagهای `job`، `cash`، `bank`، `inventory` همگام می‌شود؛ client تغییرات را چاپ می‌کند و `rp:notify` را می‌گیرد.
- رویدادهای شبکه: `rp:setJob` (اعتبارسنجی شغل)، `rp:work` (فقط شغل‌های با حقوق > 0، با cooldown `salary_interval` = ۱۲۰ ثانیه، واریز به بانک)، `rp:pay` (انتقال نقد به بازیکن دیگر، سقف `max_transfer`)، `rp:buy` (خرید با چک وزن/تعداد/سقف اینونتوری، برداشت اول از بانک سپس نقد)، `rp:use` (فقط آیتم‌های مصرفی)، `rp:dropItem`.
- Exports برای ریسورس‌های دیگر: `GetProfile`، `SetJob`، `AddMoney`، `GiveItem`، `RemoveItem`، `SaveAll`.
- پایداری: پروفایل‌ها هر ۶۰ ثانیه و هنگام `playerDropped`/`onResourceStop` در `data/profiles.txt` کنار ریسورس (از طریق `SaveResourceFile`) ذخیره می‌شوند؛ با restart سرور/ریسورس دوباره بارگذاری می‌شوند.
- تست: `rp_example_jobs_money_inventory_and_persistence` در `crates/resources/tests/resources.rs` کل چرخه را روی UDP واقعی اجرا می‌کند (ورود، شغل نامعتبر/معتبر، حقوق و cooldown با tick زمان، خرید/وزن زیاد، use/drop، exportها از ریسورس دیگر با `SetTimeout`، pay/خطاها، `playerDropped` → ذخیره فایل، و بازیابی پروفایل پس از restart موتور).

### استقرار (`deploy/`)
- `Dockerfile` (build چندمرحله‌ای `rust:1-slim-bookworm` → `debian:bookworm-slim`، کاربر غیرroot `vicenet`، کپی `examples/resources`)، `docker-compose.yml` (پورت `7777/udp`، حجم `./resources`، `--protect-state`)، `vice-server.service` (systemd سخت‌شده با `NoNewPrivileges`/`ProtectSystem=strict`/`ReadWritePaths`) و `pterodactyl-egg.json` (PTDL_v2 با متغیرهای `MAX_PLAYERS`/`TICK_HZ`/`CULL_RADIUS`/`PROTECT_STATE`).
- توضیح کامل و دستورها در `deploy/README.md`. این فایل‌ها روی مک فقط نوشته شده‌اند و اجرا/تست نشده‌اند.

### سایت و لانچر
- سایت معرفی و مرورگر سرور یک پروژه React + TypeScript + Vite جداست در `../site/` (توضیح در `../site/README.md`).
- لانچر ویندوز پروژه Rust جدا در `../launcher/` است (توضیح و دستورها در `../launcher/README.md`)؛ قابلیت Host آن همین سرور `vice-net-server` را از طریق path dependency استفاده می‌کند.

## قدم بعدی (فاز ۴)

- NUI/WebView2 (`ui_page`، `/nui/...`، `SendNUIMessage`) برای منوها و HUD به‌جای draw خام.
- تست داخل بازی پلاگین روی ویندوز (نام مدل پد، فیزیک، کلیدها) و build واقعی `vice-net.asi` + اجرای واقعی ریسورس‌ها و statebag ها روی ویندوز.
- احراز هویت بازیکن (حساب/توکن، احراز در لانچر، ban list).
- اجرای واقعی Docker/systemd/Pterodactyl روی یک سرور لینوکسی و انتشار سایت React (`../site`) روی میزبان واقعی.
- targeting گروه‌بندی در `TriggerClientEvent` و مجوزهای ریزتر برای statebag.

## 6IXM developer workflow (experimental)

Start the local example with `cargo run -p vice-net-server -- +exec examples/server.cfg`.
The config accepts `endpoint_add_udp`, `sv_maxclients`, `sv_tickrate`, `sv_cullradius`, `resources_dir`, and `ensure`.
Relative resource paths resolve next to the config file. Without a config startup list, all resources are discovered as before.

A resource may declare `shared_script`, `server_script`, or `client_script` with `.lua` or `.js` files. The JavaScript runtime currently supports `on`, `onNet`, `emit`, `emitNet`, `setTimeout`, `clearTimeout`, and `console.log`. Server `emitNet` takes a player ID (or `-1`) immediately after the event name. It uses the same network event validation and lifecycle machinery as Lua. It does not provide Node.js APIs or the full FiveM native surface.

For browser resources declare `ui_page` and list each public asset under `files`. Client scripts can call `SendNUIMessage` and `RegisterNUICallback`. The plugin starts a loopback HTTP transport and logs the resource URL; open it in a local browser. The current transport does not render an embedded in-game overlay. The example `examples/resources/identity_ui` demonstrates request and response with HTML, CSS, JS and Lua.

The `6MSTAT01` UDP query uses a fixed 32-byte request/response with an eight-byte nonce. It returns the current server player count and capacity for the web directory. The directory service only polls administrator-configured addresses.

For local browser UI development without a game process, run `cargo run -p vice-net-client-resources --bin nui-preview -- examples/resources` and open one of the printed URLs.

### Client resource downloads

The example config enables `client_downloads 1` and serves a client-only ZIP on TCP port 7777, the same number as the UDP game port. The manifest and its SHA-256 are exported at `/resources/manifest.json`; the archive at `/resources/client.zip`. Server scripts are excluded unless explicitly declared as public/shared assets. Only use the opt-in download setting for servers you trust. The download protocol is currently plain HTTP with integrity checking; server identity and signed manifests remain future work. A server administrator should open both TCP and UDP when enabling remote resource downloads and restart the server to regenerate the archive after resource changes.

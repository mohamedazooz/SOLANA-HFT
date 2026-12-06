# تدقيق البلوكرز: ما يمنع الاكتشاف والتنفيذ والاستمرار

**المصدر:** الكود المرفوع `SOLANA-HFT-main.zip` (مفكوك في `/home/claude/SOLANA-HFT-main`).
**الطريقة:** قراءة مباشرة للكود وتتبع أماكن الاستدعاء، مع التحقق من القيم الافتراضية والـ validation. كل بند عليه مسار الملف وسطره.
**ملاحظة منهجية:** ما عليه علامة "تحقق" يحتاج اختبار على devnet أو قياس قبل الاعتماد عليه.

---

## 0. الخلاصة السريعة

الـ bot الحالي **لا يكتشف أي فرصة بإعداداته الافتراضية**، والسبب الأول إنه لا يبحث أصلًا: قائمة `strategy.loops` فاضية افتراضيًا، والـ bot بيقيّم بس الـ loops المكتوبة يدويًا في JSON.

ولو اتفتحت القائمة يدويًا، فيه **ثلاث حاجات بتكسر الاستمرار**: قيود تماسك الـ snapshot بقيمة صفر، وmutex بيحبس الحالة عند الـ backpressure بدون طريقة للخروج منه، وسقف الـ priority fee الافتراضي اللي بيوصل لـ **0.007 SOL لكل صفقة**.

**إجمالي البنود: 86 بند**، موزعة كالتالي:
- **اكتشاف (قسم 2):** 17 بند (D1–D17)، منهم D1–D8 حرجة
- **استمرار المسار (قسم 3):** 17 بند (C1–C17)، منهم C1–C4 حرجة
- **تنفيذ ومال (قسم 4):** 17 بند (F1–F17)، منهم F1–F5 حرجة
- **اختناقات الأداء (قسم 5):** 22 بند (B1–B22)
- **محاسبة (قسم 6):** 7 بنود (A1–A7)، وأغلبها مكرر من تدقيق سابق مع أرقام إضافية
- **إعدادات ميتة أو مضللة (قسم 7):** 6 بنود (M1–M6)

الأولوية: البنود الحرجة (D1–D8, C1–C4, F1–F5) تُصلح قبل أي تشغيل، والباقي حسب الترتيب في القسم 12.

---

## 1. ما الذي يحكم الإعدادات اليوم (الخريطة)

| الطبقة | الآلية | الحالة |
|---|---|---|
| ملف JSON | `Config::load_file` في `arb-config/src/lib.rs` | موجود، وهو المصدر الرئيسي للـ loops والـ program IDs |
| متغيرات env | قراءة مباشرة بـ `std::env::var` في `arb-config` (حوالي 50 مفتاح) | مغطى جزئيًا |
| متغيرات env خارج الـ config | `HFT_SUBMISSION_JOURNAL`, `HFT_REALIZED_PNL_LEDGER`, `RPC_PROBE_TIMEOUT_MS` في `main.rs` | مبعثرة |
| ثوابت مكتوبة في الكود | عشرات الـ `const` في `engine.rs`, `main.rs`, `landing.rs`, `arb-tx`, `arb-provider` | لا يمكن تغييرها بدون بناء جديد |
| قيم مكتوبة داخل الدوال | مثل `DammV2Adapter::new(..., 25)` و`RaydiumClmmAdapter::new(..., 8, ...)` في `main.rs` و`clmm.rs` | مخفية تمامًا |
| قيم افتراضية بصفر | `0` معناه "لا حد" في معظم الحدود، و"معطّل" في الباقي | خطر صامت |

**النتيجة:** مفيش مكان واحد يقول "ده الإعداد الفعلي للتشغيل". البوت بيشتغل بمزيج من JSON و env وثوابت مدفونة.

---

## 2. بلوكرز الاكتشاف (P0): ما يمنع إيجاد الفرص

| # | البند | الدليل | القيمة الحالية | الأثر | اسم الـ env المقترح |
|---|---|---|---|---|---|
| D1 | قائمة الـ loops فاضية افتراضيًا | `arb-config/src/lib.rs:332` (`loops: Vec::new()`)، و`apps/bot/src/main.rs:443` | `[]` | **صفر مرشحات، صفر فرص، من غير أي خطأ ظاهر** | `LOOPS_FILE` أو `LOOPS_JSON`، و`DISCOVERY_MODE=auto` |
| D2 | لا يوجد اكتشاف تلقائي للأزواج في البوت | البحث الموجود في `scanner/scan_multi.rs` فقط (`SCAN_MAX_POOLS_PER_DEX`، `SCAN_INVENTORY_FILE`) | غير مربوط بالبوت | البوت لا يكتشف إلا ما يكتبه المستخدم يدويًا | `DISCOVERY_MODE`, `DISCOVERY_INVENTORY_FILE` |
| D3 | `kamino.reserve` افتراضيه مفتاح صفري | `arb-config/src/lib.rs:231`، والتحقق منه فقط لو مش صفر (سطر 943) | `Pubkey::default()` | القرض لا يُعرَّف، والتحقق ما بيفشلش | `KAMINO_RESERVE` (مطلوب عند وجود loops) |
| D4 | `max_slot_skew = 0` | `arb-config/src/lib.rs:183`، و`arb-types/src/lib.rs:178-200` (`coherent`) | `0` | كل الحسابات لازم تكون من نفس الـ slot بالظبط. أي فرق بسيط بين WS وHTTP يرفض الـ snapshot، وده بيرجّع HTTP refresh كل مرة | `MAX_SLOT_SKEW` (موجود، افتراضيه يحتاج تغيير) |
| D5 | `max_staleness_slots = 2` | `arb-config/src/lib.rs:182` | `2` | ضيق لخليط WS + HTTP، والصفقات بتترفض بالـ staleness كتير | `MAX_STALENESS_SLOTS` (موجود) |
| D6 | `max_bin_arrays_per_swap = 4` مع `reject_on_bin_array_bound = true` | `arb-config/src/lib.rs:184`، و`arb-strategy/src/risk.rs:234-241` | `4` و`true` | أي مسار DLMM محتاج أكتر من 4 bin arrays يترفض، فالمسارات الواسعة مستبعدة من الأساس | `MAX_BIN_ARRAYS_PER_SWAP`, `REJECT_ON_BIN_ARRAY_BOUND` |
| D7 | `quote_bin_arrays_take = 3` لـ DLMM | `MeteoraConfig::default` في `arb-config` | `3` | الـ quote بياخد 3 bin arrays بس، فالتسعير غير كامل على السيولة العميقة | `METEORA_QUOTE_BIN_ARRAYS_TAKE` (جديد) |
| D8 | `borrow_liquidity_utilization_bps = 5000` | `arb-config/src/lib.rs:319`، ويُستخدم في `engine.rs:438` | `5000` (50%) | الحجم الأقصى للقرض نصف السيولة الفعلية، فالربح المحتمل ينقص | `BORROW_LIQUIDITY_UTILIZATION_BPS` (موجود، يحتاج قياس) |
| D9 | `optimizer_candidates = 128` | `StrategyConfig::default` | `128` | ميزانية البحث عن الحجم ثابتة، وما فيش env ليها | `OPTIMIZER_CANDIDATES` (جديد) |
| D10 | `MIN_LOAN_AMOUNT = 2` | `crates/arb-executor/src/engine.rs:80` | ثابت | أصغر حجم قرض مسموح، وغير قابل للتعديل | `MIN_LOAN_AMOUNT` |
| D11 | `MAX_DISCOVERY_ROUNDS = 8` | `crates/arb-executor/src/engine.rs:35` | ثابت | لو الحسابات ما اتقفلتش في 8 جولات، الـ loop يُرفض بالكامل | `MAX_DISCOVERY_ROUNDS` |
| D12 | `MAX_WALK_STEPS = 4096` و`EXTENSION_NAV_CAP = 64` | `crates/arb-raydium/src/clmm_math.rs:50`, `:1557` | ثوابت | عدد خطوات المشي بين الـ ticks محدود، فالـ CLMM بعيد النطاق يفشل | `RAYDIUM_CLMM_MAX_WALK_STEPS` (جديد) |
| D13 | Program IDs مدفونة في الكود | `arb-config/src/lib.rs:52-62` وفي `build_dex_router` (`apps/bot/src/main.rs` حوالي سطر 2318) | ثوابت | لا يمكن التبديل بين الـ cluster أو تحديث بروتوكول بدون بناء | `DLMM_PROGRAM_ID`, `RAYDIUM_CPMM_PROGRAM_ID`, `RAYDIUM_CLMM_PROGRAM_ID`, `DAMM_PROGRAM_ID` |
| D14 | `meteora.program_id` إعداد ميت | مُعرَّف في `MeteoraConfig` ولا يُقرأ في أي مكان (تحقق بـ grep) | غير مستخدم | الإعداد يبدو فعّال لكنه لا يؤثر، وده مضلل | حذفه أو ربطه |
| D15 | قيمة `25` مكتوبة داخل `build_dex_router` لـ DAMM v2 | `apps/bot/src/main.rs` (استدعاء `DammV2Adapter::new(damm_program_id, max_slot_skew, 25)`) | `25` bps | خطوة عمق السيولة مدفونة بلا اسم | `DAMM_DEPTH_STEP_BPS` |
| D16 | قيمة `8` مكتوبة داخل `RaydiumClmmAdapter::mainnet/devnet` | `crates/arb-raydium/src/clmm.rs:74` و`:79` | `8` | معنى الرقم غير واضح من الاسم، ومدفون في المُنشئ | تسميته ثم `RAYDIUM_CLMM_TICK_ARRAYS_PER_QUOTE` أو ما يثبت أنه المعنى |
| D17 | `LandingTracker` بقيم اختبار في الاختبارات | `landing.rs:186`, `:203` | `5000, 2` | الاختبار لا يعكس الإعداد، لكن الإنتاج يستخدم الإعداد (تحقق) | لا شيء، ملاحظة توثيقية |

---

## 3. بلوكرز تكسر استمرار المسار (P0)

| # | البند | الدليل | الأثر | الإصلاح المقترح |
|---|---|---|---|---|
| C1 | **Backpressure يوقف التداول للأبد حتى يحدث reconnect** | `arb-ingestion/src/lib.rs:63` (`bounded(capacity)`)، و`apps/bot/src/main.rs:510` (`IngestionPipeline::new(16_384)`)، و`main.rs` حوالي سطر 826-860: عند فشل `publish` يتعلّم `mark_uncertain` و`has_current_snapshot = false` ويرجع. | لو الـ pipeline امتلأ مرة، الحلقة تفضل تتجاهل كل التحديثات لحد ما يحصل Connected event. مفيش مسار داخلي يعمل rebuild. | (1) `PIPELINE_CAPACITY` في env. (2) عند backpressure: rebuild داخلي بـ HTTP مش انتظار reconnect. (3) مؤقت حد أقصى للـ degraded state يطلع تنبيه. |
| C2 | `has_current_snapshot` يفضل `false` بدون مخرج ذاتي | `apps/bot/src/main.rs:587` (البداية = true)، و`:614-618`، `:637`، `:649`، `:687`، `:716`، `:736`: كلها تعمل `false`، والـ `true` يرجع بس في `Connected` بعد `rebuild_snapshot` (سطر 661) | أي حالة تعمل `false` بدون `Connected` تبقى مغلقة | تحويل الحالة لـ state machine صريح: `Live`, `Degraded`, `Rebuilding`, `Halted`، مع timeout للانتقال من Degraded إلى Rebuilding |
| C3 | `process_account_updates` بيرجع بدري لو الـ store uncertain | `apps/bot/src/main.rs` حوالي سطر 830-833: `if !*has_current_snapshot \|\| bot.store.is_uncertain() { return false; }` | حتى لو الـ rebuild اتعمل، التحديثات الجاية بتتجاهل لو الـ flag ما اتمسحش | مسح الـ flag في نفس مسار الـ rebuild الناجح، مع اختبار تكامل يثبت الاستمرار |
| C4 | `max_slot_skew = 0` يخلق حلقة HTTP refresh | `apps/bot/src/main.rs` حوالي 1100-1115: عند `is_incoherent_snapshot_error` يستدعي `refresh_loop_keys` (HTTP) في كل مرة | كل أي اختلاف slot بين حسابين = HTTP round كامل، وده بيحوّل الحلقة لـ polling | `MAX_SLOT_SKEW` افتراضي ≥ 2، وعدّاد للـ refresh بالدقيقة مع تنبيه عند التجاوز |
| C5 | Fork guard يعمل uncertain بدون مخرج واضح | `arb-state/src/lib.rs:158` (regression) و`:205` (`if is_uncertain`) | تعليم الحالة كـ uncertain لسبب داخلي (مش WS) ممكن ما يتعالجش | ربط كل uncertain بمسار recovery محدد، واختبار لكل سبب |
| C6 | Kill switch يتفعل تلقائيًا على `reconcile` fatal بدون إعادة تشغيل آمنة | `main.rs`: `kill_switch.engage("finalized reconciliation failed")` | كل fatal يتطلب تدخل يدوي، ومفيش مسار آمن للإعادة | `KILL_SWITCH_AUTO_RESET_AFTER_SECS` (افتراضي 0 = يدوي فقط) + تقرير سبب |
| C7 | `Disconnected` يوقف الحلقة حتى `Connected` | `main.rs` حوالي 633-650 | تأخير reconnect = وقف تام للتداول | ربط المزوّدين: لو فيه مزوّد بديل جاهز، التحويل تلقائيًا |
| C8 | حلقة الـ loops متتالية داخل coordinator واحد | `main.rs` حوالي 1080-1200: `for loop_def in &loops` | كل loop بيستنى اللي قبله، وفشل loop بيكمل للي بعده بس بعد وقت | تقييم متوازي للـ loops (rayon أو thread pool) مع حد أقصى للتوازي `EVAL_PARALLELISM` |
| C9 | `RECONCILE` كل 30 cycle بيوقف الحلقة | `main.rs:1283-1288` و`reconcile_once` في `main.rs:1851-1855` (fetch كل الحسابات المتتبعة بـ HTTP متزامن) | توقف دوري غير متوقع في الحلقة الساخنة | نقل الـ reconcile لـ worker منفصل، مع قفل على الحالة عند التطبيق بس |
| C10 | `MIN_BLOCKHASH_MARGIN = 2` | `crates/arb-executor/src/lib.rs:298` | لو الـ blockhash قرب ينتهي الصفقة تترفض، وده ثابت | `MIN_BLOCKHASH_MARGIN` في env مع حد أدنى 1 |
| C11 | `MAX_FEED_EVENTS_PER_TICK = 256` | `main.rs:105` | عدد الأحداث في الدفعة ثابت، ومع الضغط بيتأخر التحديث | `MAX_FEED_EVENTS_PER_TICK` |
| C12 | `LANDING_POLL_INTERVAL_MS = 1000` و`MAX_LANDING_POLLS_PER_TICK = 4` | `main.rs:98`, `:102` | اكتشاف التضمين متأخر حتى 1 ثانية، ويعمل 4 RPC متزامنة في كل tick | `LANDING_POLL_INTERVAL_MS`, `MAX_LANDING_POLLS_PER_TICK` (env) |
| C13 | `poll_ms = 1000` افتراضي | `main.rs:65-66` (CLI) | مهلة الانتظار للحدث 1 ثانية، وده وقت أقصى للـ idle | `POLL_MS` في env، وتقليل الافتراضي بعد القياس |
| C14 | `STARTUP_PROBE_TIMEOUT = 5s` | `main.rs:2714` | بدء التشغيل يفشل لو RPC بطيء أكتر من 5 ثواني | `STARTUP_PROBE_TIMEOUT_MS` |
| C15 | Provider cooldown ثابت | `arb-provider/src/lib.rs:45-46` (`MAX_FAILURES_BEFORE_COOLDOWN = 3`, `COOLDOWN_MS = 1000`) | تبديل المزوّد بقواعد ثابتة | `RPC_MAX_FAILURES_BEFORE_COOLDOWN`, `RPC_COOLDOWN_MS` |
| C16 | مهلة RPC الافتراضية 10 ثواني | `arb-provider/src/lib.rs:215` (`DEFAULT_PROBE_TIMEOUT`) | مهلة ثابتة لكل الطلبات | `RPC_REQUEST_TIMEOUT_MS` |
| C17 | مهلات الـ metrics socket ثابتة | `main.rs:2279` (500ms) و`:2280` (2s) | سيرفر المقاييس بيقفل على عملاء بطيئين | `METRICS_READ_TIMEOUT_MS`, `METRICS_WRITE_TIMEOUT_MS` |

---

## 4. بلوكرز تنفيذ وخطر مالي (P0)

| # | البند | الدليل | القيمة الافتراضية | الأثر | الإصلاح المقترح |
|---|---|---|---|---|---|
| F1 | **سقف الـ priority fee الافتراضي 0.007 SOL لكل صفقة** | `crates/arb-executor/src/engine.rs:340-346`: `configured_total = max_compute_unit_price × compute_unit_limit / 1e6`، والقيمة `5_000_000 × 1_400_000 / 1e6 = 7_000_000 lamports`. وفي `estimate_priority_fee` (`priority_fee.rs:52-60`) الـ cap هو نفس القيمة. و`max_priority_fee_lamports = 0` يعني `effective_cap = u64::MAX` (`engine.rs:85-91`) | 7,000,000 lamports | كل صفقة ممكن تدفع حتى 0.007 SOL رسوم أولوية. الصفقة الفاشلة كمان تدفعها | `MAX_PRIORITY_FEE_LAMPORTS` افتراضي له قيمة محددة، وmainnet يرفض لو صفر (validation موجود للأشياء الأخرى بس مش ده) |
| F2 | `max_tip_lamports = 0` يعني "بلا حد" | `engine.rs:85-91` و`risk.rs:269` (التحقق معطّل لو صفر) | `0` | نفس F1 للـ tip | `MAX_TIP_LAMPORTS` إلزامي على mainnet |
| F3 | `max_slippage_bps = 0` يعني "صفر تسامح" | `arb-strategy/src/tx_limits.rs:50-59`: `slippage_num = 10_000 - 0`، وده يخلي `min_out_a = amount_out` بالظبط | `0` | أي تغيّر صغير في السعر بين الـ quote والتنفيذ يخلي الـ transaction يفشل. نسبة النجاح في التضمين تنزل | `MAX_SLIPPAGE_BPS` قيمة محسوبة (مش صفر)، مع تسجيل سبب كل رفض |
| F4 | `max_notional_raw = 0` معناه بلا حد على غير mainnet | `risk.rs:226` (`!= 0` شرط) | `0` | على devnet/shadow ما فيش سقف للحجم. على mainnet الـ validation بيطلب >0 (`config.rs:779`) | لا نسمح بالصفر في أي cluster مع live |
| F5 | `max_daily_loss_lamports = 0` و`max_trades_per_minute = 0` معناهم معطّل | `risk.rs:124` و`:133` (شرط `> 0`)، و`config.rs:785` (إلزامي على mainnet فقط) | `0` | على غير mainnet مفيش حماية خسارة يومية | نفس F4 |
| F6 | `max_compute_unit_price = 5_000_000` افتراضي | `RiskConfig::default` (`arb-config/src/lib.rs`) | `5000000` micro-lamports/CU | سقف عالي جدًا على سعر الوحدة | `MAX_COMPUTE_UNIT_PRICE` مع سقف أدنى موصى |
| F7 | `compute_unit_limit = 1_400_000` افتراضي | `arb-config/src/lib.rs:186`، و`tx_limits.rs` (يُمرَّر كما هو) | `1400000` | الحد المطلوب أقصى ما يمكن، والـ scheduler يحسب تكلفة أعلى. ومفيش قياس فعلي للوحدات | `COMPUTE_UNIT_LIMIT_MODE=measured` ثم `CU_SAFETY_MARGIN_BPS` |
| F8 | `MIN_BUNDLE_TIP_LAMPORTS = 1000` ثابت | `crates/arb-tx/src/lib.rs:60` | `1000` | الحد الأدنى من Jito، ويجب أن يكون قابل للتحديث | `MIN_BUNDLE_TIP_LAMPORTS` مع تحقق مقابل `getTipAccounts` أو الوثيقة |
| F9 | قائمة `tip_accounts` مكتوبة في الكود | `JitoConfig::default` و`mainnet_tip_accounts()` (`arb-config/src/lib.rs` حوالي 358-372) | 8 حسابات ثابتة | لو Jito غيّر الحسابات، الـ tip يروح لحساب غلط، والتسوية ترفض الصفقة | `JITO_TIP_ACCOUNTS` (csv) مع `JITO_TIP_ACCOUNTS_REFRESH_SECS` |
| F10 | `loan_mint_raw_per_lamport` قيمة ثابتة في الـ config | `arb-config/src/lib.rs:283`، و`main.rs:344` | `None` (وبيرجع للإعداد وقت التسوية) | تقييم التكلفة بسعر قديم، وتسوية غير قابلة لإعادة الإنتاج | `LOAN_MINT_RAW_PER_LAMPORT` مؤقتًا، ثم أوراكل |
| F11 | `BASE_FEE_LAMPORTS_PER_SIGNATURE = 5000` ثابت ومكرر | `arb-tx/src/lib.rs:441`، `apps/bot/examples/probe.rs:31`، و`arb-tx/src/lib.rs:297` (بدون ضرب في عدد التوقيعات) | `5000` | خاطئ مع أكتر من توقيع، ومكرر | حسابه من الرسالة، و`LAMPORTS_PER_SIGNATURE` كـ override |
| F12 | `ENABLE_LIVE_SUBMIT=false` و`SIGNER_BACKEND=disabled` و`APP_MODE=read_only` افتراضيًا | `Config::default` (`arb-config/src/lib.rs:417+`) | مغلق | بوابات متعمدة، والمطلوب تفعيلها بـ env صريح، وده صح | الإبقاء عليها، مع تسجيل مصدر كل قيمة |
| F13 | `jito.bundle_enabled = false` افتراضيًا | `JitoConfig::default` | `false` | الإرسال يمر على RPC بدل Jito (تحقق من السلوك المطلوب) | `JITO_BUNDLE_ENABLED` موجود، ويحتاج تأكيد الافتراضي |
| F14 | `TX_V1_MAX_SIZE = 4096` و`TX_V1_MAX_ADDRESSES = 64` | `arb-tx/src/lib.rs:51`, `:56` | ثوابت بروتوكول | قيود حقيقية، وأي تعديل بيكسر الصفقة | إبقاؤها كثوابت مع validation |
| F15 | `MAX_COMPUTE_UNIT_LIMIT = 1_400_000` | `arb-tx/src/lib.rs:63` | ثابت بروتوكول | مش قابل للتعديل، وده صح | إبقاؤها |
| F16 | `landing_prior_bps = 2500` | `StrategyConfig::default` | `2500` | ترتيب الفرص يعتمد على prior قبل أي قياس | `LANDING_PRIOR_BPS` (موجود في الـ config، بدون env) |
| F17 | `priority_fee_percentile_bps = 7500` | `StrategyConfig::default` | `7500` (75%) | المحافظ والسريع بيدفعوا نفس النسبة | `PRIORITY_FEE_PERCENTILE_BPS` (موجود) |

---

## 5. Bottlenecks (البطء في المسار الساخن) (P1)

| # | البند | الدليل | الأثر | الإصلاح |
|---|---|---|---|---|
| B1 | 3 طلبات RPC متوازية في كل cycle قبل القرار | `apps/bot/src/main.rs` حوالي 1000-1030: `fetch_clock()` و`latest_blockhash()` و`block_height()` في كل cycle | كل cycle ينتظر أبطأ استجابة من 3 | Clock من stream (اشتراك في sysvar)، blockhash من cache يتحدث مع الـ slot |
| B2 | `discover_keys` يُستدعى لكل loop في كل cycle | `main.rs` حوالي 1127-1130 | عدد RPC متغيّر حسب الـ loops وعدد الجولات (حتى 8) | Cache للاكتشاف مع invalidation عند تغيّر الـ pool |
| B3 | `reconcile_once` يجيب كل الحسابات بـ HTTP متزامن | `main.rs:1851-1855` | توقف دوري للحلقة | Worker منفصل |
| B4 | `poll_pending` يعمل حتى 4 RPC قبل كل tick | `main.rs:1640` و`main.rs:600` | تأخير كل حدث جديد بمقدار الاستطلاع | Worker منفصل لاستطلاع الحالة |
| B5 | Journal بيكتب الملف كله ويعمل fsync في كل إرسال | `apps/bot/src/submission_journal.rs:409-440` (`serde_json::to_vec_pretty` + `sync_all`) | تكلفة O(n) لكل كتابة، وfsync على مسار الإرسال | Append-only log مع fsync على الدفعة، أو WAL بحجم ثابت |
| B6 | `RealizedPnlLedger` كمان بيكتب الملف كله | `apps/bot/src/realized_pnl_ledger.rs` | نفس B5 | نفس الحل |
| B7 | إنشاء RpcClient و`ureq` جديد لكل طلب | `main.rs:2312` (`new_rpc_with_commitment`)، `main.rs:2763` (`new_rpc`)، `main.rs:2394` (`ureq::post(url)`)، `arb-provider/src/lib.rs:337` | لا يوجد إعادة استخدام للاتصال، وكل طلب يدفع TCP+TLS | Agent مشترك لكل مزوّد |
| B8 | تقييم الـ loops متسلسل | `main.rs:1080-1200` | زمن الدورة = مجموع الـ loops | تقييم متوازي مع حد |
| B9 | `std::thread::scope` بيتعمل في كل cycle | `main.rs` حوالي 1040 | تكلفة صغيرة لكل cycle | Thread pool ثابت |
| B10 | Metrics server بيعمل `TcpListener` يدوي | `main.rs:2249-2295` | عملاء بطيئين يأخروا الحلقة لو على نفس الـ thread (تحقق) | Server منفصل |
| B11 | `priority_fee` cache بيتعمل refresh بمفتاح الحسابات | `main.rs` حوالي 2030-2060 | لو الحسابات مختلفة كل مرة، الـ cache ما بيفيدش | Cache بمفتاح الـ pool مع TTL |
| B12 | `IngestionPipeline::drain` بيحوّل كل التحديثات قبل التطبيق | `main.rs` حوالي 830-850 | تأخير طبقة إضافية | تطبيق مباشر مع batching |
| B13 | `MAX_LANDING_POLLS_PER_TICK = 4` مع `LANDING_POLL_INTERVAL_MS = 1000` | `main.rs:98-102` | تأخير اكتشاف النتيجة حتى ثانية | تقليل الفاصل بعد القياس |
| B14 | `DEFAULT_PROBE_TIMEOUT = 10s` لكل الطلبات | `arb-provider/src/lib.rs:215` | طلب معلّق يعطل الحلقة 10 ثواني | Timeout منفصل لكل نوع (state, blockhash, send) |
| B15 | `getRecentPrioritizationFees` بيتبعت كل `refresh_ms` بدون إعادة استخدام بين الـ loops | `main.rs` (`PriorityFeeCache`) | طلبات متكررة لنفس المعلومة | Cache عام |
| B16 | `coherent` بيقارن كل الـ snapshots في كل cycle | `arb-types/src/lib.rs:178-200` | O(n) في كل cycle، مع n = عدد الحسابات | تتبع الـ min/max تدريجيًا |
| B17 | `MAX_FEED_EVENTS_PER_TICK = 256` | `main.rs:105` | لو الدفعة كبيرة الحلقة تقضي وقت أطول في معالجتها | تقسيم الدفعة |
| B18 | `fetch_clock` بيتعمل كل cycle حتى لو مفيش تغيير | `main.rs` حوالي 1000-1020 | RPC إضافي بدون داعي | Clock من الـ WS stream |
| B19 | `FEE_BUCKET_LAMPORTS = 10_000` و`MAX_FEE_BUCKETS = 256` | `arb-executor/src/landing.rs:20`, `:25` | دقة نموذج التضمين ثابتة | `LANDING_FEE_BUCKET_LAMPORTS` |
| B20 | `PROBABILITY_SCALE = 1_000_000` | `landing.rs:17` | ثابت حسابي، مقبول | لا شيء |
| B21 | `alpha` للـ EWMA موجود في config ومُمرَّر، لكن الـ bucket كله global | `main.rs:409-412` | تحيّز بين الـ fee buckets | تحليل بعد القياس |
| B22 | Verify quote path ينسخ `Vec` كل مرة | `arb-executor/src/engine.rs` حوالي 1127 (في `quote_exact_in`) | تخصيص ذاكرة في الحلقة الساخنة | Buffer مُعاد استخدامه |

---

## 6. بلوكرز محاسبية (تكرار من تدقيق سابق، مع الأرقام)

| # | البند | الدليل | الأثر |
|---|---|---|---|
| A1 | رسوم التوقيع ثابتة | `arb-tx/src/lib.rs:297`، `engine.rs:422`، `probe.rs:31` | خطأ مع أكثر من توقيع |
| A2 | تقييم التكلفة بسعر ثابت | `arb-config/src/lib.rs:283`، `main.rs:344` | ربح محسوب بسعر قديم |
| A3 | التسوية ترجع للإعداد الحالي | `apps/bot/src/main.rs:1494-1496` (`pending.raw_per_lamport.or(config)`) | أرقام تاريخية تتغير بتغيّر الإعداد |
| A4 | CU limit مش مقاس | `tx_limits.rs` و`config.rs:186` | تكلفة scheduler أعلى من الفعلي |
| A5 | لا مقارنة بين التقدير والفعلي تلقائيًا | غير موجود | لا نعرف أين الخطأ |
| A6 | Token-2022 transfer fee مختلف بين DLMM و Raydium | `arb-meteora-dlmm/src/lib.rs:658-694` و`arb-raydium` | توحيد مطلوب، والتسوية لا تغطيه باختبار (تحقق) |
| A7 | رسوم القرض دقيقة في التقييم، تقريبية في البحث | `arb-kamino-klend/src/lib.rs:107-150` و`:186` | مقبول، لكن يحتاج اختبار تطابق |

---

## 7. إعدادات ميتة أو مضللة (P2)

| # | البند | الدليل | الأثر |
|---|---|---|---|
| M1 | `meteora.program_id` لا يُقرأ | `build_dex_router` يستخدم `DEFAULT_PROGRAM_ID` | إعداد يبدو فعّال وهو ميت |
| M2 | `BORROW_OPTIMIZER_MAX_EVALUATIONS` اسم قديم | موجود في `config.rs` ولا يبدو أنه مربوط بـ `optimizer_candidates` مباشرة (تحقق) | تسمية مضللة |
| M3 | `cadence_us()` مستخدم داخليًا فقط | `slot_cadence.rs` | كود شبه ميت |
| M4 | BAMOS مُصدّر في `lib.rs:19` ومستبعد في الوثائق | `arb-strategy/src/lib.rs:19` و`docs/16` سطر 113 | وثائق متعارضة |
| M5 | `optimize_loan_amount` بثوابت 10_000 مدفونة | `arb-strategy/src/optimizer.rs:118-119` | مستخدم في scanner وexamples، لا في الـ bot |
| M6 | `scanner_defaults()` مطابق لـ `RiskConfig::default()` بالاختبار | `tx_limits.rs` (الاختبار سطر 140) | نقطة جيدة للحفاظ عليها |

---

## 8. Hardcoded خارج الدوال (قائمة كاملة للـ ثوابت الإنتاجية)

| الملف | الثابت | القيمة | النوع |
|---|---|---|---|
| `arb-executor/src/engine.rs` | `MAX_DISCOVERY_ROUNDS` | 8 | تشغيلي |
| `arb-executor/src/engine.rs` | `MIN_LOAN_AMOUNT` | 2 | اقتصادي |
| `arb-executor/src/engine.rs` | `1_000_000` (تحويل micro-lamports) | 1e6 | بروتوكول |
| `arb-executor/src/lib.rs` | `MIN_BLOCKHASH_MARGIN` | 2 | تشغيلي |
| `arb-executor/src/landing.rs` | `PROBABILITY_SCALE`, `FEE_BUCKET_LAMPORTS`, `MAX_FEE_BUCKETS` | 1e6, 10000, 256 | نموذج |
| `arb-executor/src/metrics.rs` | `LATENCY_BUCKETS_NS` | مصفوفة | قياس |
| `arb-provider/src/lib.rs` | `MAX_FAILURES_BEFORE_COOLDOWN`, `COOLDOWN_MS`, `DEFAULT_PROBE_TIMEOUT` | 3, 1000, 10s | تشغيلي |
| `arb-tx/src/lib.rs` | `TX_V1_MAX_SIZE`, `TX_V1_MAX_ADDRESSES`, `MIN_BUNDLE_TIP_LAMPORTS`, `MAX_COMPUTE_UNIT_LIMIT`, `BASE_FEE_LAMPORTS_PER_SIGNATURE` | 4096, 64, 1000, 1.4M, 5000 | بروتوكول/اقتصادي |
| `arb-raydium/src/clmm_math.rs` | `MAX_WALK_STEPS`, `EXTENSION_NAV_CAP`, `MIN_TICK`, `MAX_TICK`, `FEE_DENOM` | 4096, 64, ... | بروتوكول/تشغيلي |
| `arb-raydium/src/clmm.rs` | `8` (معامل المُنشئ) و`SPACING` (في الاختبارات) | 8 | غير مسمّى |
| `arb-strategy/src/risk.rs` | `DAY_MS`, `TRADE_WINDOW_MS` | 86400000, 60000 | زمني |
| `arb-kamino-klend/src/lib.rs` | `FLASH_LOAN_DISABLED_SENTINEL`, `RESERVE_STATUS_ACTIVE` | u64::MAX, 0 | بروتوكول |
| `arb-config/src/lib.rs` | Program IDs (5) | عناوين | بروتوكول (يجب تحويلها لـ env) |
| `arb-damm-v2/src/fees.rs` | `MAX_FEE_NUMERATOR_V0/V1`, `FEE_DENOMINATOR` | بروتوكول | بروتوكول |
| `apps/bot/src/main.rs` | `CLOCK_SYSVAR_MIN_LEN` | 40 | بروتوكول |
| `apps/bot/src/main.rs` | `LANDING_POLL_INTERVAL_MS`, `MAX_LANDING_POLLS_PER_TICK`, `MAX_FEED_EVENTS_PER_TICK` | 1000, 4, 256 | تشغيلي |
| `apps/bot/src/main.rs` | `STARTUP_PROBE_TIMEOUT` | 5s | تشغيلي |
| `apps/bot/src/main.rs` | Pipeline capacity | 16384 | تشغيلي |
| `apps/bot/src/main.rs` | socket timeouts في metrics | 500ms, 2s | تشغيلي |
| `apps/bot/src/main.rs` | `build_dex_router`: `25` (DAMM), `8` (CLMM) | 25, 8 | مدفون |
| `apps/bot/src/main.rs` | `ASSOCIATED_TOKEN_PROGRAM_ID` | عنوان | بروتوكول |

---

## 9. عقد الـ env المقترح (كل التحكم في البيئة)

**المبدأ:** ترتيب الأولوية: `env > ملف الإعدادات > القيمة الافتراضية المدمجة`. ومع كل تشغيل نطبع الإعداد الفعلي مع مصدر كل قيمة (`CONFIG_DUMP=1`). ومفيش قيمة تتعدّى الـ validation.

**ملاحظات:**
- الأسماء الموجودة حاليًا تبقى كما هي (مفيش كسر للتوافق).
- الأعمدة: الاسم، النوع، الافتراضي الحالي، الافتراضي المقترح، ملاحظة.
- الافتراضي المقترح "يُعتمد بعد القياس" يعني إنه مش نهائي.

### 9.1 المخاطر (Risk)

| الاسم | النوع | الحالي | المقترح | ملاحظة |
|---|---|---|---|---|
| `MIN_NET_PROFIT_RAW` | i128 | 0 | >0 | موجود، mainnet يتطلب >0 |
| `MAX_NOTIONAL_RAW` | u64 | 0 | حد محسوب | موجود، إلزامي live |
| `MAX_PRIORITY_FEE_LAMPORTS` | u64 | 0 | حد صريح | موجود، إلزامي live (F1) |
| `MAX_TIP_LAMPORTS` | u64 | 0 | حد صريح | موجود، إلزامي live (F2) |
| `MAX_STALENESS_SLOTS` | u64 | 2 | 4 (يُقاس) | موجود |
| `MAX_SLOT_SKEW` | u64 | 0 | 2–4 (يُقاس) | موجود (D4) |
| `MAX_BIN_ARRAYS_PER_SWAP` | usize | 4 | 8 (يُقاس) | جديد (D6) |
| `REJECT_ON_BIN_ARRAY_BOUND` | bool | true | true | جديد |
| `MAX_MESSAGE_SIZE` | usize | 4096 | 4096 | جديد، مع validation |
| `COMPUTE_UNIT_LIMIT` | u32 | 1400000 | سقف، ومقاس في الإرسال | جديد (F7) |
| `COMPUTE_UNIT_LIMIT_MODE` | enum | fixed | measured | جديد |
| `CU_SAFETY_MARGIN_BPS` | u64 | 0 | 1000 (10%) | جديد |
| `MAX_COMPUTE_UNIT_PRICE` | u64 | 5000000 | يُحدد من قياس | جديد (F6) |
| `MAX_SLIPPAGE_BPS` | u64 | 0 | 30–50 (يُقاس) | موجود (F3) |
| `MAX_DAILY_LOSS_LAMPORTS` | u64 | 0 | حد صريح | موجود، إلزامي live (F5) |
| `MAX_TRADES_PER_MINUTE` | u32 | 0 | حد صريح | موجود، إلزامي live |
| `LOADED_ACCOUNTS_DATA_SIZE_LIMIT` | u32 | 67108864 | نفسه | جديد |
| `POOL_ALLOWLIST` | csv pubkeys | فاضي | فاضي أو قائمة | جديد (فاضي = بلا قيود، ويُسجل تحذير) |
| `MINT_ALLOWLIST` | csv pubkeys | فاضي | فاضي أو قائمة | جديد |

### 9.2 الاستراتيجية والاكتشاف

| الاسم | النوع | الحالي | المقترح | ملاحظة |
|---|---|---|---|---|
| `LOOPS_FILE` | path | لا شيء | ملف | جديد (D1) |
| `LOOPS_JSON` | json | لا شيء | json | جديد |
| `DISCOVERY_MODE` | `static` / `auto` | static | auto بعد التنفيذ | جديد (D2) |
| `DISCOVERY_INVENTORY_FILE` | path | لا شيء | ملف | جديد |
| `DISCOVERY_MAX_POOLS_PER_DEX` | usize | 0 | يُحدد | جديد |
| `COST_ASSET_MINT` | pubkey | لا شيء | WSOL أو USDC | جديد |
| `OPTIMIZER_CANDIDATES` | usize | 128 | 128 | جديد (D9) |
| `BORROW_LIQUIDITY_UTILIZATION_BPS` | u64 | 5000 | يُقاس، مش 5000 تلقائيًا | موجود (D8) |
| `BORROW_DEPTH_SAFETY_BPS` | u64 | 10000 | 10000 | موجود |
| `BORROW_OPTIMIZER_MAX_EVALUATIONS` | usize | - | يُربط بـ `OPTIMIZER_CANDIDATES` | موجود، اسم مضلل (M2) |
| `MIN_LOAN_AMOUNT` | u64 | 2 | 2 | جديد (D10) |
| `MAX_DISCOVERY_ROUNDS` | usize | 8 | 8 | جديد (D11) |
| `LANDING_PRIOR_BPS` | u16 | 2500 | يُقاس | موجود، بدون env (F16) |
| `LANDING_EWMA_ALPHA_BPS` | u16 | 2000 | 2000 | موجود |
| `LANDING_MIN_SAMPLES` | u32 | 8 | 8 | موجود |
| `LANDING_FEE_BUCKET_LAMPORTS` | u64 | 10000 | 10000 | جديد (B19) |
| `PRIORITY_FEE_PERCENTILE_BPS` | u16 | 7500 | يُقاس | موجود |
| `PRIORITY_FEE_REFRESH_MS` | u64 | 1000 | 1000 | موجود |
| `RECONCILE_EVERY_N_CYCLES` | u64 | 30 | وقت بدل cycles | موجود (C9) |
| `MAX_RECONCILE_SLOT_DELTA` | u64 | 5 | 5 | موجود |
| `ACCOUNT_REFRESH_SECS` | u64 | 0 | 0 | موجود |
| `LOAN_MINT_RAW_PER_LAMPORT` | `num/den` | لا شيء | يُستبدل بأوراكل | جديد (F10) |
| `JITO_TIP_PROFIT_BPS` | u16 | لا شيء | يُحدد | جديد |
| `EVAL_PARALLELISM` | usize | 1 | عدد الـ cores | جديد (C8) |

### 9.3 السوق والاتصال

| الاسم | النوع | الحالي | المقترح | ملاحظة |
|---|---|---|---|---|
| `RPC_HTTP_URL`, `RPC_HTTP_FALLBACK_URLS` | url, csv | موجود | نفسه | موجود |
| `WS_URL`, `WS_FALLBACK_URLS` | url, csv | موجود | نفسه | موجود |
| `GRPC_ENDPOINT`, `GRPC_TOKEN` | url, secret | لا شيء | لا شيء افتراضي | جديد، Yellowstone (مرحلة لاحقة) |
| `PIPELINE_CAPACITY` | usize | 16384 | 16384 | جديد (C1) |
| `POLL_MS` | u64 | 1000 | يُقاس | موجود كـ CLI، بدون env (C13) |
| `MAX_FEED_EVENTS_PER_TICK` | usize | 256 | 256 | جديد (C11) |
| `LANDING_POLL_INTERVAL_MS` | u64 | 1000 | يُقاس | جديد (C12) |
| `MAX_LANDING_POLLS_PER_TICK` | usize | 4 | 4 | جديد (C12) |
| `STARTUP_PROBE_TIMEOUT_MS` | u64 | 5000 | 5000 | جديد (C14) |
| `RPC_PROBE_TIMEOUT_MS` | u64 | 10000 | 10000 | موجود |
| `RPC_REQUEST_TIMEOUT_MS` | u64 | 10000 | يُقاس | جديد (C16) |
| `RPC_MAX_FAILURES_BEFORE_COOLDOWN` | u32 | 3 | 3 | جديد (C15) |
| `RPC_COOLDOWN_MS` | u64 | 1000 | 1000 | جديد (C15) |
| `METRICS_BIND` | addr | لا شيء | أي بورت | موجود |
| `METRICS_READ_TIMEOUT_MS`, `METRICS_WRITE_TIMEOUT_MS` | u64 | 500, 2000 | نفسه | جديد (C17) |

### 9.4 البروتوكولات والبرامج

| الاسم | النوع | الحالي | المقترح | ملاحظة |
|---|---|---|---|---|
| `DLMM_PROGRAM_ID` | pubkey | ثابت | ثابت كافتراضي | جديد (D13) |
| `RAYDIUM_CPMM_PROGRAM_ID` | pubkey | ثابت | ثابت كافتراضي | جديد |
| `RAYDIUM_CLMM_PROGRAM_ID` | pubkey | ثابت | ثابت كافتراضي | جديد |
| `DAMM_PROGRAM_ID` | pubkey | ثابت | ثابت كافتراضي | جديد |
| `KLEND_PROGRAM_ID` | pubkey | ثابت | ثابت كافتراضي | جديد |
| `KAMINO_RESERVE` | pubkey | `default` | مطلوب مع loops | جديد (D3) |
| `METEORA_QUOTE_BIN_ARRAYS_TAKE` | u8 | 3 | يُقاس | جديد (D7) |
| `DAMM_DEPTH_STEP_BPS` | u16 | 25 | 25 | جديد (D15) |
| `RAYDIUM_CLMM_TICK_ARRAYS_PER_QUOTE` | u8 | 8 | بعد التسمية (D16) | جديد، يحتاج تحقق من المعنى |
| `RAYDIUM_CLMM_MAX_WALK_STEPS` | usize | 4096 | 4096 | جديد (D12) |
| `RAYDIUM_CLMM_EXTENSION_NAV_CAP` | usize | 64 | 64 | جديد (D12) |

### 9.5 التنفيذ والـ Jito

| الاسم | النوع | الحالي | المقترح | ملاحظة |
|---|---|---|---|---|
| `APP_MODE` | enum | read_only | read_only | موجود |
| `ENABLE_LIVE_SUBMIT` | bool | false | false | موجود |
| `SIGNER_BACKEND` | enum | disabled | disabled | موجود |
| `KEYPAIR_PATH` | path | لا شيء | مرفوض على mainnet لاحقًا (S4) | موجود |
| `WALLET_PUBKEY` | pubkey | لا شيء | مطلوب مع live | موجود |
| `JITO_BLOCK_ENGINE_URL` | url | mainnet | حسب المنطقة | موجود |
| `JITO_BUNDLE_ENABLED` | bool | false | حسب القرار | موجود (F13) |
| `JITO_DBI_URL`, `JITO_DBI_UUID` | url, secret | لا شيء | لا شيء | موجود |
| `JITO_TIP_ACCOUNTS` | csv pubkeys | الثمانية | يُحدَّث | جديد (F9) |
| `JITO_TIP_ACCOUNTS_REFRESH_SECS` | u64 | 0 | 300 | جديد |
| `MIN_BUNDLE_TIP_LAMPORTS` | u64 | 1000 | 1000 | جديد (F8) |
| `MIN_BLOCKHASH_MARGIN` | u64 | 2 | 2 | جديد (C10) |
| `LAMPORTS_PER_SIGNATURE` | u64 | 5000 (من ثابت) | من الشبكة | جديد (F11) |
| `HFT_SUBMISSION_JOURNAL` | path | `data/submission-journal.json` | مسار مطلق | موجود، ولازم مطلق |
| `HFT_REALIZED_PNL_LEDGER` | path | موجود | مسار مطلق | موجود |

### 9.6 ملفات الإعداد والتحكم

| الاسم | الوظيفة |
|---|---|
| `CONFIG_PATH` | ملف JSON اختياري، والـ env يتغلب عليه |
| `CONFIG_DUMP` | `1` يطبع الإعداد الفعلي مع مصدر كل قيمة ثم يخرج |
| `CONFIG_STRICT` | `1` يفشل عند أي مفتاح غير معروف في env (بدلًا من التجاهل) |
| `CONFIG_PROFILE` | `shadow` / `canary` / `live` يحدد مجموعة افتراضيات آمنة |

---

## 10. الخطر المحدد في سلوك "صفر = معطّل"

القيمة `0` في هذا الكود بتعمل حاجتين مختلفتين حسب الحقل:

- **في الحدود (cap):** `0` يعني "لا حد". ده خطر، لأن الغياب يتحول لتسامح كامل. أمثلة: `max_priority_fee`، `max_tip`، `max_notional`، `max_daily_loss`.
- **في الشروط الإيجابية (threshold):** `0` يعني "معطّل". أمثلة: `max_slot_skew` (يعني صرامة كاملة، وده العكس)، و`max_slippage_bps` (يعني صفر تسامح).

**الإصلاح المقترح:** إلغاء الدلالة المزدوجة. كل حد يُعلن بوضوح: `UNLIMITED` أو قيمة. والـ validation يرفض `0` بالدلالة الملتبسة. ونضيف اختبار يثبت إن كل حد له دلالة واحدة موثقة.

---

## 11. ما يجب الحفاظ عليه (ليس بلوكرًا)

- بوابات الإرسال الافتراضية مغلقة (`read_only`، `disabled`، `false`). هذا صح.
- `scanner_defaults()` مربوطة بالاختبار مع `RiskConfig::default()`. نموذج يُحتذى به.
- التسوية بمعادلة صفرية، والـ journal قبل الإرسال.
- التحقق الصارم على mainnet (`max_notional`، `min_net_profit`، `daily_loss`، `trades_per_minute`) موجود، لكن يحتاج توسيع ليشمل الأسقف الثلاثة (F1, F2, F3).

---

## 12. ترتيب الإصلاح المقترح (مُختصر)

1. **فوري (قبل أي تشغيل):** F1، F2، F3، F4، F5 (الأسقف المالية)، وD4 (`max_slot_skew`)، وC1 و C2 (الاستمرار).
2. **قبل shadow:** D1–D3 (اكتشاف يشتغل فعلًا)، وD6–D8، وكل ثوابت الـ env في 9.2 و9.3.
3. **قبل canary:** A1–A4 وB5–B7 وB1–B4.
4. **بعد canary:** D2 (الاكتشاف التلقائي)، وC8 (التوازي)، وB8.


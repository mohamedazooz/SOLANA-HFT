# تقرير تشغيل البوت + Ankr + ضبط الربح/الاقتراض — 2026-12-29

## الخلاصة التنفيذية

- شُغّل البوت فعلياً في وضع **Shadow على Mainnet** (`APP_MODE=shadow`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`): لا توقيع ولا إرسال ولا مفاتيح حية استُخدمت.
- **Ankr**: المفتاح الموجود في `.env` لا يفتح Solana (كل المحاولات `403`). Solana على Ankr تتطلب **Premium** (`https://rpc.ankr.com/solana/{key}` + WSS). لم يُدخَل Ankr في المسار الحي؛ بقي Helius أساسياً + Alchemy/Solami احتياطيين (الفحص سليم).
- **أخطاء أصلحت (إعدادات فقط، حسب النطاق المقفل)**: ضبط `.env` كان يخنق الـscanner (مهلة snapshot ‏2500ms أقل من زمن RPC الفعلي، Drain ‏1800s، ‏64 إعادة تقييم/دفعة، TTL ‏30s افتراضياً مقابل زمن quote ‏66s). ثُبّت ضبط مصحّح في `.env` وتحقق بتشغيل ثانٍ خرج `exit=0` في 217s بلا أي رفض `cooling down`.
- **الربح**: لا توجد فرصة موجبة في العينتين. أفضل صافي ≈ ‎-0.00011 SOL‎ بعد الرسوم عند الحد الأدنى للقرض. مسار Meteora DLMM→DLMM المقيَّم: gross ‎-2430‎ raw — غير مربح حتى قبل رسوم الشبكة. خفض حد البروفت لن يخلق ربحاً؛ المشكلة غياب الانتشار (spread) في الأحواض المقيَّمة + زمن تقييم أطول بكثير من عمر الـslot.

## النطاق المقفل (إجابات المستخدم)

1. وضع التشغيل: Shadow `scan_multi` محدود زمنياً.
2. `ankr-agent-rpc`: تجربة endpoint سولانا بمفتاح Ankr الموجود في `.env`.
3. الربح/الاقتراض: ضبط إعدادات أولاً (config tuning)، قياس DLMM↔DLMM.
4. إصلاح الأخطاء: المعطّلة للبناء/التشغيل فقط (+ clippy للبوت)، والباقي في التقرير.
5. المدة: تشغيل سريع مرة واحدة + تقرير.

## Ankr — بحث وتحقق فعلي

مصادر رسمية (Ankr docs، آخر تحديث 2026-12-28):

- Solana **Mainnet**: Premium فقط — `https://rpc.ankr.com/solana/{apiKey}` و`wss://rpc.ankr.com/solana/{apiKey}`.
- Solana **Devnet**: Freemium/Premium — `solana_devnet`.
- الطريقة الوحيدة غير المدعومة على Solana: `getLargestAccounts`.
- الأسعار: Solana ‏500 credits/طلب HTTPS ‏(≈$0.00005)، و500/اشتراك و500/إشعار على WSS.

نتائج الفحص بالمفتاح الموجود في `.env` (دون طباعة أي سر):

| المحاولة | النتيجة |
|---|---|
| `https://rpc.ankr.com/solana/{key}` (مسار) | `404` |
| `solana_devnet` (مسار) | `404` |
| `https://rpc.ankr.com/solana?key={signed}` | `403` |
| `multichain?key={signed}` | `403` |
| Helius الحالي `getHealth` | `ok` |

السبب الأرجح (مستنتج): المفاتيح الموجودة موقّعة لسلاسل EVM ‏(ETH/BSC/Polygon/Optimism/Base عبر `multichain`) وليست مفعّلة لـSolana، وMainnet أصلاً Premium-only. **الخطوة التالية إن أردت Ankr**: إنشاء مفتاح Premium مفعّل لـSolana في لوحة Ankr ووضعه في `.env` (لا تلصقه في المحادثات)، ثم إعادة الفحص.

## البناء والاختبارات (أدلة فعلية)

| الأمر | النتيجة |
|---|---|
| `cargo check --workspace --locked` | ✅ ناجح |
| `cargo clippy -p bot --all-targets --locked -- -D warnings` | ✅ ناجح (ملف `clippy_output.txt` القديم stale — أخطاؤه غير موجودة في الشجرة الحالية) |
| `cargo test -p arb-strategy --test borrow_sizing_differential` | ✅ ‏15 ناجح، 1 مُهمَل (ignored)، 0 فاشل |
| `cargo run -p bot --bin bot -- --probe-rpc` | ✅ 3 مزودين سليمين (Helius/Alchemy/Solami)، زمن 281–584ms في الفحص الثاني |

لم يُشغَّل (خارج النطاق المقفل «المعطّلة فقط»): `cargo fmt --check` للمساحة الكاملة، `cargo test --workspace` الكامل، `bot --once` (استُعيض عنه بـ`--probe-rpc` + تشغيلَي `scan_multi` الفعليين).

## التشغيل الأول — أخطاء مكتشفة (قبل الضبط)

إعدادات: جرد مستهدف 106 أحواض (76 DLMM) + 10 احتياطيات Kamino، ‏Watch ‏60s.

- المرشحون: 216 مساراً، 84 اجتاز الـspot screener. ‏WS: ‏42 حساباً مؤكداً على shard واحد.
- أُعيد تقييم 15 مساراً فقط: 9 رُفضت بـ`all HTTP snapshot providers are cooling down`، و5 ‏`no_positive_size_after_modeled_costs`، و1 ‏marginal.
- زمن إعادة التقييم p95 ‏‎66.1s‎ مقابل عمر slot ‏~0.4s — النتائج قديمة بنيوياً عند اكتمالها.
- انتهاء صلاحية في الطابور: 45؛ انتقالات deferred تراكمية: 69,044.
- العملية خرجت `exit=-1 (0xffffffff)` بعد ‏~1009s دون تقرير نهائي. لا يوجد panic/error في السجلات؛ السبب غير مثبت (قد يكون إنهاءً خارجياً وقت بدء نسخة أخرى عند 16:45) — **غير مؤكد ويحتاج تحقيقاً منفصلاً**.

### جذور الأسباب في الكود/الإعداد

- `apps/bot/src/scanner/scan_multi/snapshot.rs:512`: إن كان كل المزودين في cooldown يُرفض الـquote فوراً.
- `snapshot.rs:541`: أي رفض تحقق من الـslot يبرّد المزود ثانيتين — مع 4 عمّال يتوازون يمكن أن «تنهار» المزودات الثلاثة بالتناوب.
- `.env`: ‏`SCAN_HTTP_SNAPSHOT_TIMEOUT_MS=2500` بينما زمن RPC الفعلي 1.1–2.2s لطلبات بسيطة (أكبر بكثير لـ100 مفتاح)، ومحاولة واحدة فقط.
- `.env`: ‏`SCAN_FINAL_DRAIN_TIMEOUT_SECONDS=1800` (الحد الأقصى) — سبب بقاء العملية ~17 دقيقة.
- `.env`: ‏`SCAN_MAX_REEVALS_PER_TICK=64` وغياب `SCAN_QUOTE_TASK_TTL_MS` (افتراضي 30s < زمن quote).

## الإصلاحات المطبقة (`.env` فقط — لا تغيير كود)

11 قيمة حُدّثت + 3 أُضيفت (مفاتيح غير سرية؛ `.env` مُهمَل من Git):

| المفتاح | قبل | بعد |
|---|---|---|
| `SCAN_WS_MAX_CONNECTIONS` | 128 | 4 |
| `SCAN_WS_SHARD_SIZE` | 1000 | 200 |
| `SCAN_WS_MAX_ACCOUNTS` | 128000 | 800 |
| `SCAN_MAX_WS_ACCOUNT_SUBSCRIPTIONS` | 0 | 800 |
| `SCAN_HTTP_SNAPSHOT_MAX_PARALLEL` | 1 | 4 |
| `SCAN_HTTP_SNAPSHOT_TIMEOUT_MS` | 2500 | 10000 |
| `SCAN_HTTP_SNAPSHOT_MAX_ATTEMPTS_PER_PROVIDER` | 1 | 2 |
| `SCAN_PARALLEL_REEVAL_WORKERS` | 2 | 4 |
| `SCAN_MAX_REEVALS_PER_TICK` | 64 | 8 |
| `SCAN_FINAL_DRAIN_TIMEOUT_SECONDS` | 1800 | 120 |
| `RPC_MAX_FAILURES_BEFORE_COOLDOWN` | 2 | 3 |
| `SCAN_QUOTE_QUEUE_CAPACITY` | (افتراضي) | 256 |
| `SCAN_QUOTE_TASK_TTL_MS` | (افتراضي 30s) | 180000 |
| `SCAN_MIN_NET_PROFIT_RAW` | (افتراضي 0) | 0 (صريح) |

أُصلح أيضاً خطأ أدخله هذا التعديل نفسه (سطرا فاصل بلا `#` كسرا محمّل `.env` عند الفحص الأول) — أُصلح وثُبّت بالفحص الناجح بعده. **تنبيه**: أي نسخة `scan_multi` تعمل الآن في جلسة أخرى حمّلت الإعدادات القديمة في الذاكرة؛ يجب إعادة تشغيلها لتلتقط الضبط الجديد.

## التشغيل الثاني — تحقق (مع تحفظ)

خرج `exit=0` في 217s، بلا أي رفض `cooling down`، وانتهاءات طابور = 0. أفضل صافي ‎-0.000105 SOL‎ (Raydium-CLMM→CLMM، قرض 1,000,000 raw، gross ‏‎-300‎).

**تحفظ موثّق**: أثناء هذه الجولة بدّلت جلسة متزامنة (مستخدم/جلسة أخرى على نفس الشجرة) ملف الجرد إلى `mainnet-full-universe-wsol-only-normalized-2026-12-29.json` (10,657 حوضاً؛ 9,307 بعد الترشيح) وكتبت `SCAN_INVENTORY_FILE` في `.env` عند 16:47:54. لذلك الجولة الثانية ليست مقارنة تفاح-بتفاح مع الأولى (222 مساراً مجدولاً من كون أكبر، وقُيّم 16 فقط داخل نافذة الـdrain). الاستنتاجات المشتركة الصالحة: الخروج النظيف والغياب التام لانهيار الـcooldown.

## الربح والاقتراض بين أحواض Meteora

- حدود القرض المقيدة فعلياً: `[1,000,000 , 3,000,000,000]` raw ‏(0.001–3 SOL) — الحد الأدنى من احتياطي Kamino، والأعلى من سيولة المسار/السياسة. رسم Kamino الفعلي في الجولة الثانية: 10 raw على 1,000,000 ‏(0.001%).
- **DLMM→DLMM (الجولة 1)**: gross ‎-2430‎ raw عند أصغر قرض، صافي بعد رسوم الشبكة (5,000) والpriority (25,000) أكثر سلبية — `UNPROFITABLE_GROSS`. الـoptimizer اختار الحد الأدنى (أقل خسارة) والبوابة رفضت — سلوك صحيح fail-closed.
- **DAMM-V2→DLMM→DLMM (الجولة 2)**: gross ‎-8571‎، صافي ‎-0.000114 SOL‎.
- 9 مسارات في الجولة 2 رُفضت في الـmarginal pre-filter (انتشار بلا رسوم لا يغطي رسم القرض) قبل أي sizing — صحيح ومقصود.
- مسار واحد قُيّم 36 حجماً وكلها رُفضت بحد الـprice-impact.

**الاستنتاج**: لا يوجد ربح يُستخرج بخفض `MIN_NET_PROFIT_*` (القيمتان الحالية 10,000 lamports تافهة أصلاً مقابل 30,000 رسوم نموذجية). رافعات الربح الحقيقية مرتبة:

1. **زمن التقييم** (p95 ‏48–66s): حتى لو ظهر انتشار فسيصيخ قبل اكتمال الـquote. إصلاحه جذرياً = تقليل مكالمات الـsnapshot لكل مسار (حزم أكبر/ذاكرة مشتركة) ومزود أقرب — عمل كود، خارج نطاق «إعدادات فقط» الحالي.
2. **الإنتاجية**: 16 تقييماً دقيقاً من 222 مجدولاً داخل نافذة الـdrain — تحسين جودة الـspot-screener أو إطالة الـdrain عند الحاجة.
3. **عينة أوسع/أطول**: أحواض DLMM العميقة قد تُظهر انتشاراً عابراً لا يظهر في 30–60 ثانية.
4. **Ankr Premium**: فقط لتنويع المزودين وخفض الزمن إن كان أقرب جغرافياً — غير مثبت بعد ولا يمكن إثباته بالمفتاح الحالي.

## المخاطر والمسائل المفتوحة

- **جلسات متزامنة على نفس الشجرة**: رُصدت كتابة خارجية لـ`.env` وملف الجرد أثناء التشغيل. أي تشغيلين متوازيين يتنافسان على نفس مفاتيح RPC ويشوّهان القياس. يُنصح بجلسة كتابة واحدة.
- **أسرار محلية**: `.env` يحتوي مفاتيح مزودين عديدين (منها في query strings). لم تُطبع في هذا التقرير. إن شُارك الملف يوماً مع أي جهة: تدوير المفاتيح إلزامي.
- سبب خروج الجولة الأولى بـ‎-1‎ غير مثبت.
- انهيار الـcooldown المتسلسل (`snapshot.rs:541`) لم يُصلح في الكود — خُفف بالضبط فقط؛ قد يعود تحت ضغط أعلى.
- الشجرة فيها 57 ملف Rust معدّلاً مسبقاً قبل هذه الجلسة (لم ألمس أي ملف كود) وفروع/تعديلات غير مسلّمة كثيرة — لم يُعمل أي commit.

## الملفات المتغيرة في هذه الجلسة

- `.env` (مُهمَل من Git): قيم الضبط أعلاه فقط.
- `artifacts/ankr-quick-probe-20261229.log`، `artifacts/ankr-quick-probe2-20261229.log`
- `artifacts/shadow-ankr-quick-20261229.jsonl` (+ `.stderr.log`)
- `artifacts/shadow-fixed-env-20261229.jsonl` (+ `.stderr.log`)
- `artifacts/ankr-quick-borrow-test-20261229.log`
- `docs/reports/RUN-ANKR-QUICK-2026-12-29.md` (هذا الملف)

## الأوامر الدقيقة المنفذة

```text
cargo check --workspace --locked                                  → نجاح
cargo clippy -p bot --all-targets --locked -- -D warnings         → نجاح
cargo test -p arb-strategy --test borrow_sizing_differential      → 15 passed, 1 ignored
cargo run -p bot --bin bot -- --probe-rpc                         → 3/3 providers healthy
cargo run -p bot --bin scan_multi   (watch=60, ضبط عملية مؤقت)    → exit=-1, 9× cooling-down
cargo run -p bot --bin scan_multi   (watch=30, .env المثبّت)      → exit=0, 217s, 0× cooling-down
Ankr probes: getHealth/getSlot × {solana, solana_devnet, ?key=}  → 404/403
```

## حالة الاكتمال

اكتمل النطاق المقفل بالكامل: تشغيل فعلي، تجربة Ankr بالمفتاح الحالي حتى نتيجتها القاطعة، إصلاح الإعدادات المعطّلة وإثباتها بتشغيل ناجح، وتقرير. الباقي (إصلاح كود الـcooldown، خفض زمن الـquote، مفتاح Ankr Premium، جلسة أطول/أوسع لاصطياد انتشار موجب) أعمال تالية تحتاج قراراً منفصلاً.

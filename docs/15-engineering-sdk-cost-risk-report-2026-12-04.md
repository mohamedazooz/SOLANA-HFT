# تقرير التكاليف، إعدادات المخاطر وخريطة SDK — 2026-12-04

> مراجعة محلية للمستودع وإعداداته، اختبارات مستهدفة، اختبارات اتصال قراءة فقط، ومراجعة مراجع SDK الرسمية. لا يتضمن إرسال معاملات أو توقيع صفقات.

## 1. الملخص التنفيذي

- رأس المال المرجعي من إعدادات المشغل: 25 SOL.
- الحد الحجمي: 10 SOL أو 500 USD؛ عند سعر القياس 69.3975 USD/SOL يكون حد 500 USD هو الأشد، أي نحو 7.20487049 SOL.
- حد الربح الأدنى: 10,000 lamports = 0.00001 SOL.
- حدود الخسارة الاسمية: 5 USD يوميًا و1.5 USD في الساعة.
- وضع التشغيل في .env: DRY_RUN=true، EXECUTE_LIVE=false، SOLANA_LIVE_EXECUTION=false، LIVE_EXECUTION_ARMED=false.
- لا يوجد دليل أن حدود 25 SOL / 10 SOL / 500 USD / daily loss / hourly loss كلها تُحمّل إلى RiskConfig. وجودها في .env لا يثبت أنها مطبقة.
- اختبارات arb-damm-v2 المستهدفة نجحت: 35 unit tests + 12 fixture/integration tests. واختبارات arb-protocol-interface نجحت: 5/5.
- لا توجد نتيجة حديثة مكتملة لاختبار workspace الشامل ضمن هذه الجلسة؛ لا يُعلن المشروع جاهزًا للإنتاج بناءً على الاختبارات المستهدفة فقط.

## 2. حساب رأس المال والحدود

سعر القياس من CoinMarketCap API المرتبط بمفتاح الخدمة في وقت القياس: 1 SOL = 69.3975 USD. عند المقارنة مع صفحات الأسعار العامة وقت البحث ظهرت أسعار أقل ومتباينة (CoinGlass نحو 64.64 USD، وCoinMarketCap converter نحو 66.85 USD، وCoinGecko نحو 68.04 USD). لذلك استخدمت 69.3975 USD في تحويل حد 500 USD إلى SOL باعتباره السعر الأعلى في العينة، أي الحجم الأقل والأكثر تحفظًا. هذا ليس oracle لتنفيذ التداول؛ يجب اعتماد سعر on-chain حديث في risk gate. المصادر العامة: https://www.coinglass.com/currencies/SOL?type=spot وhttps://coinmarketcap.com/converter/solana/usd/ وhttps://www.coingecko.com/en/coins/solana

| البند | القيمة | المقابل التقريبي |
|---|---:|---:|
| رأس المال | 25 SOL | 1,734.9375 USD |
| حد الحجم الأول | 10 SOL | 693.9750 USD |
| حد الحجم الثاني | 500 USD | 7.20487049 SOL |
| الحجم الأشد | min(10 SOL, 500 USD) | 7.20487049 SOL |
| حد الربح الأدنى | 10,000 lamports | 0.00001 SOL / 0.000693975 USD |
| حد الخسارة اليومي | 5 USD | 0.07204870 SOL |
| حد الخسارة الساعي | 1.5 USD | 0.02161461 SOL |
| الخسارة اليومية من رأس المال | 5 USD | 0.2882% |
| الخسارة الساعية من رأس المال | 1.5 USD | 0.0865% |

لا يُفترض أن 25 SOL كلها متاحة كرصيد قابل للإنفاق؛ يجب خصم الاحتياطي التشغيلي ورسوم المعاملات ورصيد fee payer والـ Jito tip وأي التزامات أخرى.

## 3. تكاليف المعاملة وحد الربح

توثيق Solana يحدد base fee حاليًا بـ 5,000 lamports لكل توقيع. رسوم الأولوية في legacy/v0 تُحسب من CU price × CU limit / 1,000,000 مع التقريب للأعلى. في Transaction v1 تكون رسوم الأولوية قيمة lamports إجمالية في إعداد الرسالة. تُفرض رسوم المعاملة حتى عند فشل التنفيذ.

عند سعر القياس:
- 5,000 lamports = 0.000005 SOL ≈ 0.0003469875 USD.
- 10,000 lamports = 0.00001 SOL ≈ 0.000693975 USD.
- الحد الأدنى لـ Jito bundle tip هو 1,000 lamports، لكنه حد قبول أدنى وليس tip تنافسيًا مضمونًا.

إذا كان min_net_profit_raw=10,000 يعني صافي الربح بعد كل التكاليف، فالحد النظري للناتج الإجمالي قبل التكاليف، مع توقيع واحد وبدون priority fee أو tip أو flash-loan fee، هو:
15,000 lamports gross = 10,000 net + 5,000 base fee.

مثال توضيحي فقط: base fee 5,000 + Jito tip 1,000 + priority fee 0 + flash fee 0 + net hurdle 10,000 = 16,000 lamports gross. ليس هذا تقديرًا لصفقة فعلية.

ملاحظة على حدود الكود الافتراضية: RiskConfig يضع compute_unit_limit=1,400,000 وmax_compute_unit_price=5,000,000 micro-lamports/CU، ما ينتج 7,000,000 lamports (0.007 SOL) قبل الحد المطلق. لكنه يضع max_priority_fee_lamports=1,000,000، والمحرك يأخذ الأصغر؛ لذلك سقف priority fee الافتراضي الفعلي هو 1,000,000 lamports = 0.001 SOL ≈ 0.0693975 USD عند سعر القياس. هذا يساوي 100 مرة حد الربح الأدنى 10,000 lamports، لذا يجب أن يكون سعر الأولوية الفعلي ديناميكيًا ومحدودًا حسب صافي الربح، لا استخدام السقف كرسوم مستهدفة.

إذا فُعّل Jito bundle مع one signer واستخدمنا الحد الأدنى للـ tip (1,000 lamports) وسقف priority fee الافتراضي (1,000,000 lamports)، فالـ gross المطلوب للوصول إلى net hurdle=10,000 يصبح 1,016,000 lamports = 0.001016 SOL ≈ 0.07050786 USD، قبل إضافة Kamino origination fee. هذا سيناريو حدّي وليس سعر tip مقترحًا؛ tip auction الفعلي قد يكون أعلى.

استعلام getRecentPrioritizationFees أعاد 150 عينة لكل من أربعة RPC endpoints؛ كانت P50/P75/P90/maximum كلها صفرًا في هذه اللقطة. هذا لا يضمن أن تكلفة الأولوية ستكون صفرًا وقت الإرسال. يجب أخذ عينة مرتبطة بالحسابات المقفلة للمعاملة، ثم تطبيق حد أعلى تشغيلي.

## 4. معادلة صافي الربح المعتمدة

في crates/arb-strategy/src/lib.rs::evaluate_loop:

- gross_profit_raw = closing_leg.amount_out - total_repayment.
- total_repayment = principal + Kamino origination fee وفق FlashLoanTerms.
- cost_lamports = network + priority + Jito tip.
- تُحوّل رسوم lamports إلى raw units لعملة القرض بتحويل محافظ (ceiling) باستخدام loan_mint_raw_per_lamport.
- net_profit_raw = gross_profit_raw - converted_external_costs.

رسوم DEX ورسوم protocol وToken-2022 transfer fees تدخل في amount_out الخاص بالـ quote، وتُسجل في FeeLedger للتدقيق. لا تخصم رسوم DEX مرة ثانية من amount_out إذا كانت قد خُصمت بالفعل داخل quote؛ ذلك double counting.

في crates/arb-executor/src/engine.rs يعاد تقييم الخطة بعد احتساب tip الديناميكي، ويُفرض حد الربح الصافي أيضًا في min_amount_out للـ closing swap. هذا دفاع إضافي وليس بديلًا عن المحاكاة والتحقق من حالة الحسابات.

## 5. فجوة حرجة: .env مقابل إعدادات التطبيق

Config::load_or_default يستدعي with_env_overrides، لكن لا يوجد استدعاء ظاهر لتحميل ملف .env نفسه (مثل dotenv loader). لذلك لا تُقرأ قيم الملف تلقائيًا لمجرد وجوده؛ يجب أن تكون متغيرات البيئة مُصدّرة إلى العملية أو يضاف loader واختبار له.

المفاتيح التي يربطها arb-config حاليًا تشمل:
- APP_MODE, SOLANA_CLUSTER
- RPC_HTTP_URL, SOLANA_RPC_PRIMARY, SOLANA_RPC_URL, ALCHEMY_RPC_URL, HELIUS_RPC_URL
- SOLANA_RPC_FALLBACK_1..8 وfallback lists
- WS_URL, SOLANA_WS_PRIMARY, HELIUS_WS_URL, ALCHEMY_WS_URL
- SOLANA_WS_FALLBACK_1 وSOLANA_WS_RPC_FALLBACK_1..8 وfallback lists
- SIGNER_BACKEND, ENABLE_LIVE_SUBMIT, KEYPAIR_PATH
- JITO_BLOCK_ENGINE_URL, JITO_BUNDLE_ENABLED, JITO_DBI_URL, JITO_DBI_UUID

مفاتيح موجودة في .env مثل ENABLE_SOLANA_JITO, MAX_TRADE_SIZE_SOL, MAX_TRADE_SIZE_USD, MIN_NET_PROFIT_LAMPORTS, MAX_DAILY_LOSS_USD, MAX_HOURLY_LOSS_USD لا تظهر ضمن overrides التي تمت مراجعتها. كذلك لم يظهر تطبيق مباشر لحدي الخسارة اليومي والساعي. يجب اعتبارها فجوات إعدادات P0 قبل أي تشغيل حي.

والأخطر أن RiskConfig::default يضع min_net_profit_raw=1 وmax_notional_raw=10,000 raw units. إذا كانت عملة القرض SOL، فهذا الحد الحجمي الافتراضي يساوي 10,000 lamports فقط (0.00001 SOL)، وليس 10 SOL. لذلك لا تُعتبر أرقام المشغل نافذة على المحرك حتى تُربط صراحةً بإعدادات config وتُختبر. كذلك لا يُشغّل التطبيق Jito bundles بمجرد ENABLE_SOLANA_JITO؛ الاسم الذي يقرأه هو JITO_BUNDLE_ENABLED. وعند تفعيل bundle دون tip policy موجبة، قد يُنشئ المحرك bundle بلا tip، بينما توثيق Jito يشترط tip للمنافسة في auction.

لا يجوز تحويل حد USD إلى SOL بسعر ثابت؛ يجب أن يعتمد على مصدر سعر موثوق وحداثة معلومة، أو يُرفض التشغيل عند غياب السعر. الأفضل استخدام on-chain oracle داخل snapshot متسق.

## 6. نتائج فحص مزودي الشبكة (قراءة فقط)

قياسات أولية من الجهاز المحلي. أُخفيت URLs والمفاتيح؛ الأرقام من طلبات قليلة ولا تمثل percentile إنتاجيًا.

### RPC

| Endpoint key | getSlot latency | النتيجة |
|---|---:|---|
| SOLAMI_RPC_2 | 484 ms | نجح |
| SOLANA_RPC_FALLBACK_1 | 617 ms | نجح |
| SOLANA_RPC_FALLBACK_2 | 730 ms | نجح |
| SOLANA_RPC_PRIMARY | 1,172 ms | نجح |
| BEAVER_RPC_URL | — | فشل |
| TITAN_RPC_URL | — | رد غير صالح/لم يُرجع Slot صالحًا |

### WebSocket

| Endpoint key | latency | النتيجة |
|---|---:|---|
| SOLANA_WS_PRIMARY | 600 ms | JSON-RPC slotSubscribe نجح |
| SOLANA_MAINNET_PUBLIC_WS | 716 ms | JSON-RPC slotSubscribe نجح |
| HELIUS_WS_URL | 1,097 ms | JSON-RPC slotSubscribe نجح |
| SOLANA_WS_3_URL | 1,014 ms | اتصل لكن لم يُرجع رد JSON-RPC متوقعًا |
| SOLANA_WS_2_URL | — | فشل |
| ALCHEMY_WS_URL | — | فشل |
| SHYFT_RPC_WS_URL | — | فشل |

### Jito

اختُبرت getTipAccounts للـ Block Engine الأساسي ومناطق New York وFrankfurt وAmsterdam وTokyo. كل endpoint أعاد 8 tip accounts. أفضل latency في العينة كانت Frankfurt ≈ 306 ms، ثم Block Engine الأساسي ≈ 529 ms. هذه عينة اتصال فقط؛ لا تقيس زمن قبول bundle أو landing أو finality.

لا يُعتمد اختيار نهائي لمزود واحد قبل 100–500 عينة متكررة في أوقات مختلفة، وقياس p50/p95/p99، ومعدل الفشل، وslot lag، ووقت reconnect، واكتمال account notifications. لا تستخدم PumpPortal event socket كبديل لـ Solana JSON-RPC PubSub.

فجوة wiring: أسرع RPC في العينة SOLAMI_RPC_2 ليس ضمن أسماء aliases التي يقرأها arb-config مباشرةً؛ يلزم وضعه في SOLANA_RPC_FALLBACK_N أو إضافة alias صريح. كذلك SOLANA_MAINNET_PUBLIC_WS وSOLANA_WS_3_URL لم يظهر أنهما ضمن قائمة aliases الحالية، وJITO_FRANKFURT_URL/JITO_NY_URL وغيرها لا تُختار تلقائيًا لأن التطبيق يقرأ JITO_BLOCK_ENGINE_URL فقط. قياس endpoint لا يعني أن التطبيق يستخدمه.

## 7. خريطة SDK الحالية والقرار

| البروتوكول | الموجود في workspace | القرار |
|---|---|---|
| Meteora DLMM | arb-meteora-dlmm يستخدم Meteora commons مثبتًا على commit محدد | الإبقاء على الرسمي؛ تحديث pin فقط بعد quote parity وfixture tests |
| Meteora DAMM v2 | arb-damm-v2 adapter محلي مع state/fees/math/instruction tests | الإبقاء؛ الاختبارات المستهدفة نجحت |
| Raydium CPMM | arb-raydium مع creator-fee decode/math وport للـ curve/instruction من مصدر البرنامج وIDL؛ pin الحالي 3d691227 | الإبقاء مؤقتًا؛ راجع diff مقابل تحديثات 2026-09 وInitializeV2 بتاريخ 2026-10-30 قبل اعتماد المصدر كأحدث parity |
| Raydium CLMM | arb-raydium مع tick math وstate/quote adapter؛ pin الحالي 6d7a0f82 | الإبقاء مؤقتًا؛ راجع أحدث program/IDL ووسع live fixture parity |
| Kamino kLend | arb-kamino-klend يستخدم klend-interface مثبتًا على commit محدد | الإبقاء؛ لا تحدّث دون مراجعة layout/fee parity |
| Orca Whirlpools | غير موجود كـ adapter في workspace | تكامل تالٍ مستقل؛ لا تضف high-level SDK 8.0.0 مباشرة |
| Raydium AMM v4 | غير موجود؛ مختلف عن CPMM وCLMM ويعتمد على market/OpenBook account graph | adapter مستقل بعد تقييم السوق والسيولة، لا تعِد استخدام CPMM adapter |
| Jito | dispatcher مخصص داخل arb-executor | الإبقاء على custom client بعد اختبارات protocol contract |

### مراجع SDK الحديثة

- Solana official Rust crates: https://solana.com/developers/docs/clients/official/rust
- Solana transaction size/version docs: https://solana.com/developers/docs/core/transactions
- Solana fee structure: https://solana.com/developers/docs/core/fees/fee-structure
- Meteora official Rust integration (commons): https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- Meteora DLMM official SDK repository: https://github.com/MeteoraAg/dlmm-sdk
- Orca official SDK repository: https://github.com/orca-so/whirlpools
- Orca high-level Rust SDK 8.0.0 manifest: https://docs.rs/crate/orca_whirlpools/8.0.0/source/Cargo.toml.orig
- Orca low-level client 8.0.0 manifest: https://docs.rs/crate/orca_whirlpools_client/8.0.0/source/Cargo.toml.orig
- Raydium official repositories: https://github.com/raydium-io
- Raydium CPMM instructions: https://github.com/raydium-io/raydium-docs-v1/blob/main/products/cpmm/instructions.mdx
- Jito bundle docs: https://docs.jito.wtf/bundles/
- Jito low-latency send / tips: https://docs.jito.wtf/lowlatencytxnsend/

### Raydium coverage gap

المشروع لا يدعم Raydium AMM v4 حاليًا؛ وجود CPMM وCLMM لا يعني تغطية Raydium بالكامل. AMM v4 له account graph وتعاملات market مختلفة، لذلك يحتاج adapter مستقل مع account discovery وstate validation وquote parity. كما أن CPMM source pin في الكود هو 3d691227، بينما وثائق Raydium الحالية تشير إلى تحديث برنامج CPMM في 2026-09 وإضافة InitializeV2 بتاريخ 2026-10-30. يجب مقارنة source/IDL الحاليين مع الـ pinned port، خصوصًا creator-fee flags والـ pool state، حتى لو بقيت تعليمات swap الحالية دون تغيير.

### Orca compatibility decision

Orca orca_whirlpools 8.0.0 / orca_whirlpools_client 8.0.0 use Solana 3.x crates. The current workspace already isolates a Solana 2.x protocol-adapter line and a Solana 4.x transaction-v1 boundary. Adding Orca high-level dependencies directly would introduce a third set of Solana types. Recommended implementation:
1. Add a dedicated arb-orca-whirlpools crate; keep network I/O in ingestion only.
2. Evaluate orca_whirlpools_core as pure quote math first; decode Whirlpool and tick-array accounts only from SnapshotView.
3. If the low-level client is needed for IDL instruction/account generation, isolate Solana 3.x types inside the adapter and convert public keys/instructions by bytes at a single tested boundary.
4. Test tick-array traversal, exact-in rounding, fee tier/protocol fee, adaptive-fee state if enabled, Token-2022 transfer fees, remaining accounts, and quote-to-instruction account parity.
5. Add the adapter to MultiDexRouter only after recorded mainnet fixtures match official SDK/on-chain outputs in both directions.

### Meteora candidate crate

A newer meteora-dlmm 0.2.0 crate appeared in docs.rs with a standalone, no-RPC quote engine and explicit Token-2022 refusal semantics. Its publisher/provenance and parity with the official Meteora commons revision must be verified before adoption. It is a candidate for independent differential testing, not a replacement for the official SDK at this stage.

### Raydium

Raydium's official organization lists Rust program repositories, IDLs, TypeScript SDK v2, and other tools. The current Rust adapter ports official program math and instruction contract. Keep source pins and fixture provenance. Do not add third-party crates that claim to be official without checking ownership, release provenance, source correspondence, and account/instruction parity.

### Jito

Official docs state bundles contain up to five transactions and are sequential/atomic, but a bundle submission response is not a landing guarantee. The minimum tip is 1,000 lamports, not a competitive bid guarantee. Keep tip sampling dynamic and place the tip in the same transaction as the strategy when feasible, with status confirmation and uncle-block safeguards.

## 8. Transaction v1 / 4096-byte status

The workspace declares Solana message/transaction 4.x aliases in the arb-tx boundary and enforces a 4,096-byte local envelope cap. Solana's current transaction documentation describes v1 as the 4,096-byte format. Local compilation and serialization do not prove that every upstream RPC provider, Jito route, or current leader accepts it. Keep provider-specific capability probes and live acceptance tests as a release gate. Never silently downgrade a v1 transaction to v0 if that changes account coverage or atomicity.

## 9. الاختبارات والنتيجة الحالية

نجح:
- cargo fmt --all -- --check في الفحص السابق.
- git diff --check في الفحص السابق.
- cargo test -p arb-protocol-interface -p arb-damm-v2 --all-targets: 35 + 12 + 5 tests passed.

غير مثبت:
- اكتمال cargo test --workspace --all-targets.
- تكامل Orca adapter (غير موجود بعد).
- قياس p95/p99 مستقر لمزودي RPC/WS/Jito.
- قياس live opportunity جديد ومتزامن على جميع pools.
- قبول Transaction v1 عبر كل مزود RPC/Jito على mainnet.
- تفعيل حدود USD/daily/hourly من .env داخل RiskConfig.

## 10. بوابات P0 قبل Canary أو Production

1. تحميل .env بطريقة صريحة وآمنة أو تمرير متغيرات البيئة من المشغل، مع اختبارات تثبت أن التطبيق يرى المفاتيح المقصودة فقط.
2. تحميل .env صراحةً ثم توحيد aliases؛ لا تعتبر ENABLE_SOLANA_JITO مرادفًا تلقائيًا لـ JITO_BUNDLE_ENABLED قبل mapping واختبار واضح.
3. توصيل MIN_NET_PROFIT_LAMPORTS إلى risk.min_net_profit_raw عند loan mint SOL، وضبط max_notional_raw بوحدات mint الصحيحة، أو استخدام حقول typed لكل mint.
4. تطبيق حد notional USD باستخدام سعر حديث موثوق مع max-age، وإلا رفض التشغيل عند غياب السعر.
5. تنفيذ daily/hourly realized-loss guard بساعة monotonic/persistent state، مع kill switch واختبارات restart.
6. فرض تحقق يمنع تفعيل Jito bundle دون tip policy صالحة؛ ثم تنفيذ Orca Whirlpools وRaydium AMM v4 كـ adapters مستقلة بعد source/IDL parity.
7. إنهاء workspace tests وClippy وfixture parity وsimulation على mainnet state قبل أي live gate.
8. قياس latency percentiles وslot lag وreconnect والـ dropped updates تحت حمل.
9. لا تُحمّل private key أو signer إلا بعد موافقة منفصلة وتحقق من app mode؛ تبقى اختبارات هذا التقرير read-only.

## 11. حدود هذا التقرير

لا توجد صفقة حقيقية محسوبة من quote حي حديث ومتزامن؛ لذلك لا يمكن إعطاء expected daily profit أو ROI أو win rate. الحسابات أعلاه تحويلات وحدود تكلفة مبنية على الإعدادات وسعر SOL المرجعي فقط. يجب تشغيل probe على pools محدثة، وحساب كل اتجاه وحجم، وإظهار gross/net/flash fee/DEX fees/priority/tip مع slot وprovenance قبل تقدير الربحية.
\n\n### License status update — 2026-12-21\n\nThe earlier Orca adapter recommendation is superseded by the current upstream license terms. The official `orca-so/whirlpools` LICENSE states that the software is available under a restricted Orca License from 2025-02-27, with non-commercial uses described separately and prior written consent required for uses outside those grants, including uses that could benefit a competitor. The HFT arbitrage use case must not assume permission. Keep `arb-orca-whirlpool` and `orca_whirlpools_core` out of the active workspace until written permission is obtained and reviewed. Do not add a `cargo-deny` exception as a substitute for permission.\n
# تدقيق شامل لمجلد `main-knowledge` ومقارنة الدوال والتحسينات المطلوبة

**التاريخ:** 2026-12-16
**النطاق:** فحص شامل لأركان `main-knowledge/` الأربعة (`Solana-DeFi-Knowledge/`, `knowledge/raydium/`, `knowledge/jito/`, `Anza-Docs/`) ومقارنتها بالكود الحالي دون تعديل الشيفرة البرمجية.

> **Historical snapshot — not a current HEAD checklist.** This report records findings against the code state inspected on 2026-12-16. PR #111 subsequently changed protocol adapters, transaction sealing, submission transport, scanner hydration, and Jito execution wiring. Revalidate each item against the current branch before treating it as open; resolved items must not be reintroduced as current defects.

---

## 1. الخلاصة التنفيذية والأولويات

- **لا توجد فجوات P0 (حرجة) في صيغ التسعير الأساسية**: كل مسارات التسعير الحالية في Raydium CPMM/CLMM وMeteora DLMM/DAMM v2 وKamino KLend واستراتيجية التوجيه تعتمد على حسابات أعداد صحيحة محكومة (`checked` / `u128` / `U256`) دون `f32`/`f64` في قرارات التنفيذ.
- **فجوات P1 (مهمة — صحة وأمان التنفيذ)**: ملاحظات تاريخية حول Token-2022 TLV/extensions، وقيود `seal_message_v1`، و`jitodontfront`، وحدود معدل طلبات Jito. ملاحظة `sendTransaction`/70-30 الواردة في نسخة سابقة صُححت أدناه: مسار RPC العادي ليس Jito Block Engine.
- **فرص P2 (تحسين أداء وتطابق أدق)**: `11` نقطة تشمل إزالة تخصيصات متكررة في `require_discriminator` و`analytical.rs` و`flash_loan_terms`، وتخزين متغيرات البيئة وPDAs، وتحسينات حزم Jito و`RpcBlockhashSource`.

---

## 2. الركن الأول: Raydium CPMM و CLMM (`main-knowledge/knowledge/raydium/` مقابل `crates/arb-raydium/`)

| المكون / القاعدة | المرجع في `main-knowledge/knowledge/raydium/` | التنفيذ في `crates/arb-raydium/src/` | الحالة |
| --- | --- | --- | --- |
| معرفات البرامج (`CPMM`, `CLMM`) | `reference/program-addresses.md:33-34` | `lib.rs:40-44` (`CPMMoo8...`, `CAMMCzo...`) | متطابق |
| منحنى وتقسيم `SwapBaseInput` (CPMM) | `products/cpmm/math.md:54-77`, `fees.md:76-115` | `cpmm.rs:228-281` (`cpmm_swap_base_input`) | متطابق |
| اتجاه `creator_fee_on` (CPMM) | `products/cpmm/fees.md:129-134` | `cpmm.rs:395-409` (`is_creator_fee_on_input`) | متطابق |
| استبعاد الرسوم المتراكمة من الخزائن | `products/cpmm/fees.md:148-155` | `cpmm.rs` (`net_vault_amounts`) | متطابق |
| تعليمة `SwapBaseInput` (13 حساباً) | `products/cpmm/instructions.md:314-329` | `cpmm.rs:928-1015` (`build_swap_instruction`) | متطابق |
| خطوة المبادلة `compute_swap_step` (CLMM) | `products/clmm/math.md:62-110` | `clmm_math/swap_step.rs:23-136` | متطابق |
| نوافذ الزمن الديناميكية `DynamicFeeInfo` | `products/clmm/fees.md:88-94` | `clmm_math/pool_state.rs:137-156` (`update_reference`) | متطابق |
| مراكم التقلب `update_accumulator` | `products/clmm/fees.md:99-101` | `clmm_math/pool_state.rs:158-170` | متطابق |
| سقف رسوم CLMM بنسبة 10% (`100_000`) | `products/clmm/fees.md:107-113`, `math.md:313-325` | `clmm_math/pool_state.rs:172-192` (`fee_rate`) | متطابق* (انظر P2) |
| أوضاع `CollectFeeOn` (`0`/`1`/`2`) | `products/clmm/fees.md:56-66` | `clmm_math/pool_state.rs:275-285` (`is_fee_on_input`) | متطابق |
| تتبع الـ ticks والـ bitmap والامتداد | `products/clmm/math.md:62-97`, `ticks-and-positions.md` | `clmm_math/swap.rs:235-580`, `bitmap.rs:377-494` | متطابق |
| تعليمة `SwapV2` + امتدادات + مصفوفات | `products/clmm/instructions.md:428-443` | `clmm.rs:1210-1307` (`build_swap_instruction`) | متطابق |
| رسوم نقل Token-2022 (`ceil` + سقف) | `products/cpmm/math.md:106-128`, `clmm/fees.md:235-240` | `lib.rs:236-310`, `cpmm.rs:787-829`, `clmm.rs:927-999` | متطابق |

### الفجوات والتحسينات المطلوبة في Raydium
- **P1 — امتدادات Token-2022 الممنوعة و`SupportMintAssociated`** (`crates/arb-raydium/src/lib.rs:166-205`, `cpmm.rs:987`, `clmm.rs:1265`): `decode_mint` يرفض فقط `TransferHook` النشط ولا يرفض `NonTransferable` / `ConfidentialTransferMint` أو الامتدادات غير المدعومة، كما لا يضيف `SupportMintAssociated` PDAs في `build_swap_instruction` عند الحاجة.
- **P2 — التحقق من `base_fee_rate > 100_000` (D2)** (`crates/arb-raydium/src/clmm_math/pool_state.rs:188-191`): `fee_rate` يجمع ثم يطبق `.min(100_000)`؛ إذا كان `AmmConfig.trade_fee_rate > 100_000` يتم تقليصه بصمت بدلاً من رفضه.
- **P2 — تخصيصات المسار السريع** (`crates/arb-raydium/src/lib.rs:148-156`, `cpmm.rs:985`): `require_discriminator` ينشئ `Vec<u8>` في كل فك ترميز بدلاً من فحص `data.get(..8) == Some(&expected)` أولاً؛ و`cpmm.rs:985` يعيد حساب `find_program_address` في كل `build_swap_instruction` بدلاً من تخزينه في `RaydiumCpmmAdapter`.

---

## 3. الركن الثاني: Meteora و Kamino والاستراتيجية (`main-knowledge/Solana-DeFi-Knowledge/`)

| المجال | المرجع في `Solana-DeFi-Knowledge/` | موقع الكود | الحالة |
| --- | --- | --- | --- |
| رياضيات DLMM والرسوم الديناميكية و`Swap`/`Swap2` | `02-METEORA/dlmm-formulas.md`, `dlmm-instructions.md` | `crates/arb-meteora-dlmm/src/lib.rs:112,1608,1814` | متطابق (مفوض إلى `commons` `1532e54`) |
| منحنيات DAMM v2 والرسوم المجدولة وتقسيم البروتوكول | `02-METEORA/damm-v2-formulas.md` | `crates/arb-damm-v2/src/swap_math.rs`, `fees.rs`, `lib.rs:855-925` | متطابق |
| Token-2022 TLV و`TransferHook` المُلغى في DAMM v2 | `02-METEORA/damm-v2-token-2022.md:136-160` | `crates/arb-damm-v2/src/lib.rs:212-222` | فجوة P1/P2 |
| تعليمة مبادلة DAMM v2 ومرسل الإحالة | `02-METEORA/damm-v2-instructions.md:74-87` | `crates/arb-damm-v2/src/lib.rs:62,1026,1033` | فجوة P2 |
| رسم إنشاء القرض السريع وABI Kamino KLend | `01-KAMINO/flash-loans.md`, `KAMINO-FLASH-LOAN-SDK-AND-PROGRAM-CONTRACT.md` | `crates/arb-kamino-klend/src/lib.rs:150,291,332` | متطابق (مع نقطتي P2) |
| دفتر الرسوم وبوابات الربح والرياضيات المحكومة | `03-ARBITRAGE-HFT/ATOMIC-ARBITRAGE-AND-FEE-LEDGER.md`, `PROTOCOL-QUOTE-MATH.md` | `crates/arb-strategy/src/lib.rs`, `optimizer.rs`, `crates/arb-math/src/lib.rs` | متطابق |

### الفجوات والتحسينات المطلوبة في Meteora / Kamino / Strategy
- **P1 — تمرير بيانات Token-2022 التالفة في DAMM v2** (`crates/arb-damm-v2/src/lib.rs:212`): `unpacked.get_extension_types().unwrap_or_default()` يعامل بيانات TLV التالفة كأنها بلا امتدادات (fail-open) بعكس `arb-meteora-dlmm` و`arb-raydium`؛ يجب إرجاع خطأ فك الترميز.
- **P2 — رفض `TransferHook` المُلغى في DAMM v2** (`crates/arb-damm-v2/src/lib.rs:213-217`): المرجع يسمح بـ `TransferHook` إذا كان `program_id` و`authority` غير معينين، بينما المحول يرفضه بالكامل.
- **P2 — `REFERRAL_NONE_SENTINEL` و`swap` القديم في DAMM v2** (`crates/arb-damm-v2/src/lib.rs:62,1026,1033`): يستخدم `DAMM_V2_PROGRAM_ID` الثابت بدلاً من `self.program_id`، ويستخدم `swap` بدلاً من `swap2`.
- **P2 — تكرار تخصيص `Vec<Pubkey>` ورسوم نقل القرض السريع في Kamino** (`crates/arb-kamino-klend/src/lib.rs:291-330`): `flash_loan_terms` يستدعي `required_account_list` مرتين، ولا يتحقق من وجود `TransferFeeConfig` على عملة القرض السريع نفسها.
- **P2 — تخصيصات `BigRational` في التحجيم التحليلي** (`crates/arb-strategy/src/analytical.rs`): `Mobius::compose` و`BTreeSet<Rat>` يخصصان على الـ heap في كل عملية كسرية.
- **برامج غير مطبقة بالتصميم (تتطلب ADR عند إضافتها)**: `DAMM v1`, `DBC`, `DLMM Pro`, `Dynamic Vault`, `Kamino Multiply`.

---

## 4. الركن الثالث: Jito والهبوط (`main-knowledge/knowledge/jito/` مقابل `arb-executor`, `arb-tx`, `apps/bot`)

| المجال | مواصفة Jito | الكود الحالي | الحالة / الفجوة |
| --- | --- | --- | --- |
| إرسال الحزم والترميز (`base64`، حد 5 معاملات، DBI) | `low-latency-transaction-send.md:188-235`, `bam/bundles.md:16-67` | `crates/arb-executor/src/lib.rs:206-252, 294-338` | مطبق (P2: `dispatch_bundle` لا يمرر `x-jito-auth` الاختياري إلى Block Engine) |
| الإكرامية داخل نفس المعاملة ومنع ALT والحد الأدنى 1,000 | `:205, 614-625, 760-766` | `crates/arb-tx/src/lib.rs:955-1000`, `engine.rs:581-585, 613, 1414` | مطبق (P2: لا يوجد تحقق رصيد صريح بعد المبادلة لحماية uncled blocks) |
| `jitodontfront` | حساب read-only ببادئة `jitodontfront` وأول معاملة بالحزمة (`:553-603`) | `engine.rs:148, 636, 1436` -> `arb-tx/src/lib.rs:932-940, 1104-1112` | **فجوة P1**: يُضاف إلى `swap_b.accounts` دون التحقق من سلامة `remaining_accounts` لكل DEX أو التحقق من بادئة `jitodontfront` |
| تحجيم الإكرامية ورسوم الأولوية | `sendBundle`: الإكرامية فقط؛ Jito `sendTransaction`: 70/30 و`bundleOnly=true` | عند تفعيل `config.jito.bundle_enabled` يمرر `Executor` المعاملة إلى `BundleDispatcher`؛ أما `apps/bot/src/transports.rs` فيرسل عبر RPC العادي فقط عند تعطيل مسار الحزم | **تصحيح للتدقيق السابق:** غياب 70/30 و`bundleOnly=true` في `KeypairSubmitter` ليس عيبًا بحد ذاته؛ هذا ليس طلب Jito Block Engine. يجب إبقاء مسار RPC المباشر منفصلًا عن Jito Bundle. **P2:** مصدر tip-floor يستخدم REST؛ تقييم `tip_stream` يبقى تحسينًا مستقلًا |
| استعلام حالة الحزم وحدود المعدل (1 req/s، حد 5 معرفات) | `:287, 409, 692-704` | `rpc.rs:333-381` + `pending.rs:549-590` يجمعان حتى 5 معرفات | **فجوة P1**: `bundle_status` في `rpc.rs:293-330` يرسل طلبين لكل معرف مفرد، و`query_bundle_statuses` (`arb-executor/src/lib.rs:393-406`) لا يقسم على 5، ولا يوجد محدد معدل مشترك `1 req/s` مع `sendBundle` |

---

## 5. الركن الرابع: Anza و Runtime و Transaction v1 (`main-knowledge/Anza-Docs/`)

| المجال | مرجع Anza / Agave | حالة الكود |
| --- | --- | --- |
| Transaction v1 (SIMD-0385) | `0x81`, حد 4096 بايت، 64 عنواناً ثابتاً، بلا ALTs، `TransactionConfig` | مطبق في `crates/arb-tx/src/lib.rs:45-64, 434-474, 1157-1221` |
| ميزانية الحوسبة والذاكرة | `MAX_COMPUTE_UNIT_LIMIT = 1_400_000`, `256 KiB` heap, `64 MiB` loaded accounts | مطبق في `V1Budget::validate` (`arb-tx/src/lib.rs:451-473`) عدا الحد الأعلى لـ loaded accounts |
| Blockhash و Nonces | صلاحية 150 slot؛ `AdvanceNonceAccount` غير مطلوب للـ HFT | `RpcBlockhashSource` (`apps/bot/src/transports.rs:156-244`) TTL 400ms |
| استهلاك WS/RPC و Alpenglow | `confirmed` + `base64` للمعاملات >1232B | مطبق في `data_feed.rs:877-878, 976` و`rpc_transport.rs:243` |

### الفجوات والتحسينات المطلوبة في Anza / TX v1 / Ingestion
- **P1 — تجاهل قيود المستدعي في `seal_message_v1`** (`crates/arb-tx/src/lib.rs:1171, 1209`): يتجاهل `constraints.max_priority_fee_lamports` (`let _ = ...`) ويفحص `size_bytes > TX_V1_MAX_SIZE` بدلاً من `constraints.max_message_size`.
- **P1 — مسار `KeypairSubmitter::submit_signed_wire`** (`apps/bot/src/transports.rs:278-289`): يرسل مباشرة عبر `call_url(&self.rpc_url, ...)` دون failover من `PooledRpcTransport` ودون `maxRetries: 0` عند `skipPreflight: true`.
- **P2 — الحد الأعلى لـ `loaded_accounts_data_size_limit`** (`crates/arb-tx/src/lib.rs:458-463`): يتحقق من `== 0` فقط دون سقف `64 MiB` (`MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES`).
- **P2 — استعلامان متسلسلان في `RpcBlockhashSource`** (`apps/bot/src/transports.rs:181-243`): `latest_blockhash()` ينفذ `getLatestBlockhash` ثم `getBlockHeight`، و`block_height()` لا يحدث الذاكرة المخبأة عند الفقد.
- **P2 — قراءة `env::var` متكررة في `data_feed.rs`** (`crates/arb-ingestion/src/data_feed.rs:787-792`): `WS_SUBSCRIBE_CONCURRENCY` و`WS_SUBSCRIBE_PACING_MS` يُقرآن في كل دفعة اشتراك بدلاً من `OnceLock`.

---

## 6. خطة التنفيذ المقترحة حسب الأولوية

1. **المرحلة 1 (أمان وصحة التنفيذ — P1)**:
   - إصلاح `unwrap_or_default()` على Token-2022 TLV في `arb-damm-v2/src/lib.rs:212` وإضافة فحص الامتدادات الممنوعة و`SupportMintAssociated` في `arb-raydium/src/lib.rs`.
   - تفعيل فحص `constraints.max_priority_fee_lamports` و`constraints.max_message_size` في `arb-tx/src/lib.rs:1171,1209`.
   - تأمين `jitodontfront` (التحقق من البادئة وتمرير آمن لـ `remaining_accounts`)، وتوحيد تجميع `query_bundle_statuses` بحد 5 معرفات + محدد معدل `1 req/s` مع Jito، وإضافة failover + `maxRetries: 0` و`bundleOnly=true`/70-30 split لمسار `sendTransaction`.
2. **المرحلة 2 (تطابق دقيق وأداء — P2)**:
   - رفض `AmmConfig.trade_fee_rate > 100_000` في Raydium CLMM (`pool_state.rs:188-191`)، وإزالة تخصيص `Vec` في `require_discriminator`، وتخزين authority PDA في `RaydiumCpmmAdapter`.
   - تخزين `WS_SUBSCRIBE_*` عبر `OnceLock` في `data_feed.rs`، وتحديث `RpcBlockhashSource`، وتقليل تخصيصات `flash_loan_terms` و`analytical.rs` وDAMM v2 `swap2`/revoked `TransferHook`.

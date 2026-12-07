# تقرير التحول المؤسسي والتشغيل الفعلي والإثبات على Solana Devnet

> **تاريخ التوثيق:** 2026-12-06  
> **البيئة المختبرة:** `SOLANA_CLUSTER=devnet` (`APP_MODE=canary`, `ENABLE_LIVE_SUBMIT=true`, `SIGNER_BACKEND=file`)  
> **عنوان المحفظة العامة المستخدمة على Devnet:** `2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n` *(ملاحظة أمان: المفاتيح الخاصة وروابط الـ API لا تُحفظ أبدًا في Git؛ ملف المفاتيح في `secrets/solana_keypair.json` محمي عبر `.gitignore`)*  

---

## 1. الخلاصة التنفيذية

تم تنفيذ حزمة الإصلاحات المعمارية والأمنية والمحاسبية الواردة في [الخطة المؤسسية (أرشيف)](../archive/INSTITUTIONAL-TRANSFORMATION-PLAN.md) و[تدقيق البلوكرز (أرشيف)](../archive/BLOCKERS-AUDIT.md) — الحالة الحالية: [DISCOVERY_AUDIT](../audit/DISCOVERY_AUDIT.md)، ثم تصحيح معوّقات التشغيل على شبكة `devnet` وتشغيل البوت والماسح فعليًا حتى **تنفيذ وتأكيد (`finalized`) صفقة أربيتراج قروض فورية مربحة على السلسلة**:

- **التوقيع النهائي على Devnet:** `7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wkVpmZ4w9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA`
- **الـ Slot المؤكد:** `530093245` (`err: None`)
- **القرض الفوري (Kamino kLend):** اقتراض `16,384` raw WSOL وسداده ذريًا في نفس المعاملة (`0` رأس مال مستخدم من المحفظة في عملية المبادلة)
- **المسار:** `BnWJAjCiEjJSXwJvhFG7cFse1A3AFPuQpkqk49YDM1AA` (Meteora DLMM) $\to$ `FKdFgMY1A2GyUschUKjDvmMEsgYmgiC51Ucw1WwgjUzG` (Meteora DLMM) عبر التوكن الوسيط `96mmVbdMphYdqCf3z37uXih7zjHQRCAV6oxJxYiYqhzh`
- **الربح الإجمالي المحقق في WSOL ATA:** **`+3,663,935` lamports (`+0.003663935 SOL`)**
- **الرسوم الفعلية المخصومة:** `705,000` lamports (`5,000` رسوم توقيع + `700,000` رسوم أولوية؛ استهلاك `127,260` Compute Units مطابق تمامًا لتقدير `Measured CU`)
- **صافي الربح النهائي المحقق on-chain:** **`+2,958,935` lamports (`+0.002958935 SOL`)** — بانحراف **`0` lamports** عن حساب المحرك.

---

## 2. الإصلاحات المؤسسية المنفذة في المشروع

### أ) الأمان، الـ CI/CD، وإدارة المفاتيح
- حذف سير العمل غير الآمن `.github/workflows/antigravity-agent.yml` (**S1**).
- تحصين [`.github/workflows/rust.yml`](../../.github/workflows/rust.yml) و[`.github/workflows/devnet-smoke.yml`](../../.github/workflows/devnet-smoke.yml) بصلاحيات `permissions: contents: read` وإضافة فحوصات `gitleaks` و`cargo-audit` و`cargo-deny`.
- إضافة [`deny.toml`](../../deny.toml)، [`.gitleaks.toml`](../../.gitleaks.toml)، [`.pre-commit-config.yaml`](../../.pre-commit-config.yaml)، ودليل [`docs/security/branch-protection-and-secrets.md`](../security/branch-protection-and-secrets.md).
- إضافة `/secrets/` و`*_keypair.json` إلى [`.gitignore`](../../.gitignore) لحماية ملفات المفاتيح و`.env*`.
- دعم `SignerBackend::EnvKeypair`، و`SignerPolicy` لقوائم البرامج وسقف التحويل في [`crates/arb-tx/src/lib.rs`](../../crates/arb-tx/src/lib.rs)، وملف `KILL_SWITCH_FILE` وأوامر `--kill-switch-engage` / `--kill-switch-reset`.
- الإبقاء على الإرسال الحي معطّلًا افتراضيًا في [`Config::default()`](../../crates/arb-config/src/lib.rs) و[`.env.example`](../../.env.example) (`APP_MODE=read-only`, `SIGNER_BACKEND=disabled`, `ENABLE_LIVE_SUBMIT=false`).

### ب) الإعدادات، عقد البيئة، وفصل Devnet عن Mainnet
- إكمال عقد المتغيرات البيئية في [`crates/arb-config/src/env.rs`](../../crates/arb-config/src/env.rs) و[`crates/arb-config/src/validate.rs`](../../crates/arb-config/src/validate.rs):
  - دعم `CONFIG_DUMP`، `CONFIG_STRICT`، `CONFIG_PROFILE`، `CONFIG_PATH`، و`UNLIMITED_CAP` (`UNLIMITED`) لإزالة غموض `0 = بلا حدود` على السقوف.
  - فصل نقاط اتصال Devnet داخل `apply_endpoint_overrides`: عندما يكون `SOLANA_CLUSTER=devnet`، يقرأ المحرك فقط `RPC_HTTP_URL` / `DEVNET_RPC_HTTP_URL` / `SOLANA_DEVNET_RPC_URL` / `SHYFT_DEVNET_RPC_URL` و`WS_URL` / `DEVNET_WS_URL` ولا يخلط أبدًا روابط أو fallbacks خاصة بـ Mainnet.
- تحديث [`.env.example`](../../.env.example) بالكامل ليتطابق مع جميع المتغيرات المنفذة فعليًا في `arb-config` و`scan_multi`.
- إتاحة حدود المشي في Raydium CLMM ديناميكيًا عبر `RaydiumClmmAdapter::with_walk_limits` في [`crates/arb-raydium/src/clmm.rs`](../../crates/arb-raydium/src/clmm.rs).

### ج) المحاسبة، الأوراكل، المخاطر، ورسوم المعاملات
- إنشاء [`crates/arb-strategy/src/costs.rs`](../../crates/arb-strategy/src/costs.rs): نموذج `OracleQuote` و`PriceOracle` و`StaticConfigOracle`، وفحص حداثة وثقة الأوراكل (`OracleStale` / `OracleConfidence`)، ورسوم `token2022_transfer_fee_ceil`، والتحقق من توازن القيد المزدوج الصفري (`verify_double_entry_zero_sum`).
- تحديث [`crates/arb-strategy/src/risk.rs`](../../crates/arb-strategy/src/risk.rs): إزالة تجاوزات `0 = معطّل`، وإضافة `PoolExposureLedger` وتطوير `KillSwitch`.
- تحديث [`crates/arb-tx/src/lib.rs`](../../crates/arb-tx/src/lib.rs): حساب رسوم التوقيع الكاملة شاملة الـ precompile signatures (`signature_fee`) ودعم `jitodontfront` عبر `ComposeOptions`.
- تحديث [`crates/arb-executor/src/engine.rs`](../../crates/arb-executor/src/engine.rs): تفعيل `ComputeUnitLimitMode::Measured` افتراضيًا (محاكاة لقياس الـ CU الفعلي -> إعادة ختم المعاملة -> إعادة المحاكاة للتحقق) وربط الأوراكل و`PoolExposureLedger` وقياسات مراحل التنفيذ.
- ترقية [`apps/bot/src/submission_journal.rs`](../../apps/bot/src/submission_journal.rs) إلى v4 بـ WAL (`.wal.jsonl`) ومنع التكرار عبر `(signature, blockhash)`، وترقية [`apps/bot/src/realized_pnl_ledger.rs`](../../apps/bot/src/realized_pnl_ledger.rs) إلى v2 بالقيد المزدوج، مع تسوية نهائية صلبة في [`apps/bot/src/pending.rs`](../../apps/bot/src/pending.rs) تُطلق `KillSwitch` تلقائيًا عند وجود فرق غير مفسّر.

### د) الشبكة، الاستمرارية، وتوحيد المسارات
- إنشاء [`crates/arb-provider/src/rpc_transport.rs`](../../crates/arb-provider/src/rpc_transport.rs) (`PooledRpcTransport` بمسبح اتصالات `ureq::Agent` مشترك، cooldown تلقائي، وتوحيد `simulate_v1_wire`) ومشاركته بين البوت والماسح (`scan_multi`).
- إنشاء [`crates/arb-ingestion/src/yellowstone.rs`](../../crates/arb-ingestion/src/yellowstone.rs) (`YellowstoneGrpcConfig` و`MultiSourceNormalizer` لإزالة التكرار بالثلاثي `(pubkey, slot, write_version)` ورفض `ShredStream`).
- استبدال متغير الحالة البولياني في [`apps/bot/src/feed.rs`](../../apps/bot/src/feed.rs) و[`apps/bot/src/lifecycle.rs`](../../apps/bot/src/lifecycle.rs) بآلة الحالة `FeedState` (`Live` / `Degraded` / `Rebuilding` / `Halted`) مع التعافي التلقائي عبر إعادة بناء لقطة HTTP عند `backpressure` أو `is_uncertain()`.
- إضافة إعادة جلب متزامنة (`refresh_loop_keys`) داخل حلقة التقييم في [`apps/bot/src/cycle.rs`](../../apps/bot/src/cycle.rs) والتقييم المتوازي للحلقات (`EVAL_PARALLELISM`)، وتحسين وضوح أخطاء `simulateTransaction` في [`apps/bot/src/transports.rs`](../../apps/bot/src/transports.rs) بتضمين الـ program logs.
- توحيد الماسح مع البوت عبر اختبار التكافؤ العشوائي `bot_and_scanner_paths_achieve_100_case_randomized_parity` في [`apps/bot/src/scanner/scan_multi/tests.rs`](../../apps/bot/src/scanner/scan_multi/tests.rs)، وتصحيح وثائق BAMOS في [`docs/16-boundary-aware-sizing.md`](../16-boundary-aware-sizing.md) و[`docs/guides/dalil-ar.md`](../guides/dalil-ar.md) / [`docs/audit/dalil.md`](../audit/dalil.md)، وإضافة ADR [`0003-institutional-architecture.md`](../adr/0003-institutional-architecture.md) وRunbook [`institutional-ops.md`](../runbooks/institutional-ops.md).

---

## 3. المعوّقات التي ظهرت عند تشغيل Devnet وكيفية حلها

| # | العائق المرصود عند التشغيل | السبب الجذري | الحل المنفذ |
|---|---|---|---|
| 1 | `bot --probe-rpc` فحص سيرفرات Mainnet رغم `SOLANA_CLUSTER=devnet` | `arb-config/src/env.rs` كان يقرأ `SOLANA_RPC_PRIMARY`/`FALLBACK_1..8` من `.env` بدون عزل لوضع Devnet | تعديل `apply_endpoint_overrides` لعزل مسار `Cluster::Devnet` وقراءة `DEVNET_*` فقط |
| 2 | توقف التشغيل: `no arbitrage loops configured` | عدم وجود ملف حلقات أو ملف discovery قبل التشغيل | تشغيل `scan_multi` لحفظ `data/devnet-inventory.json` وربط `DISCOVERY_MODE=auto` |
| 3 | توقف التشغيل: `missing wallet_pubkey` حتى في `read-only` | البوت يحتاج `WALLET_PUBKEY` لاشتقاق الـ ATAs في المحاكاة | ضبط `WALLET_PUBKEY` ليطابق المحفظة في `secrets/solana_keypair.json` |
| 4 | 36 رفضًا بـ `snapshot incoherent: spread N slots` | تباعد slots بين الحلقات المشتركة في `flash_reserve` أثناء الجلب المتتابع على RPC العام | إضافة إعادة الجلب المتزامنة في `cycle.rs` + ضبط `MAX_SLOT_SKEW=250` + تفعيل Helius Devnet + `api.devnet.solana.com` fallback -> انخفض الرفض إلى **0** |
| 5 | رفض الصفقة عند المحاكاة on-chain بخطأ `Anchor Custom 3012 (AccountNotInitialized)` | المحفظة لم تكن تملك حسابات Token (**ATAs**) لـ `WSOL` والعملة الوسيطة على Devnet | إنشاء الـ ATAs بالمعاملة `bzjJs2C8FZaMFnzShdFyG7MgUengDY7cjHvtymvUQFsnZFPwYqPf3YWJFVt6RfAxGncifnxTx3KfmsD9TAvz2Vm` فتمررت المعاملة فورًا ونجحت on-chain |

---

## 4. نتائج مسح الفرص على Devnet (`scan_multi`)

نتائج الجرد والقياس المحفوظة محليًا في `data/devnet-inventory.json`:
- **إجمالي المسابح النشطة المحتفظ بها:** `150` مسبحًا (`DLMM=50, CLMM=50, CPMM=50, DAMM=0`) بعد تصفية المسابح الفارغة والميتة.
- **احتياطيات Kamino الصالحة:** `116` عملة من أصل `348` reserve.
- **المسارات المقيّمة:** `50` مسارًا (`35` مرفوضة في الـ optimizer، `10` صافيها سلبي بعد الرسوم الأساسية، و**5 فرص إيجابية مبدئيًا قبل رسوم الأولوية الحية**):

| المسار | العملة المقترضة $\to$ الوسيطة | المسابح (`DEX`) | حجم القرض (`raw`) | صافي الربح المبدئي (`raw`) |
|---|---|---|---|---|
| **#11** | `WSOL` $\to$ `2iZf6nqh7UvxQg8qQWnm4abEemZWqcnuZBoTQunpovwk` | `TWsAV8FT...` $\to$ `GznJAQ88...` (`Raydium-CLMM`) | `16,777,216` | `36,936,017` |
| **#14** | `WSOL` $\to$ `2iZf6nqh7UvxQg8qQWnm4abEemZWqcnuZBoTQunpovwk` | `TWsAV8FT...` $\to$ `Crs1wC9B...` (`Raydium-CLMM`) | `16,777,216` | `36,876,265` |
| **#24** | `WSOL` $\to$ `96mmVbdMphYdqCf3z37uXih7zjHQRCAV6oxJxYiYqhzh` | `BnWJAjCi...` $\to$ `FKdFgMY1...` (`Meteora-DLMM`) | `16,384` | **`3,658,935`** |
| **#26** | `WSOL` $\to$ `9C85yp5DLAAeZJTN1pPmfE4hAW59Aru48y1pgVFnZfKa` | `3hwSoL6A...` $\to$ `5mdCFBhd...` (`Meteora-DLMM`) | `16,384` | `130,988` |
| **#42** | `WSOL` $\to$ `HWsLumrv4byqgkaiMPp6zZjLpiMpfDB43d2wbTSvbVRi` | `Er4tyRSw...` $\to$ `J27V7Tko...` (`Meteora-DLMM`) | `8,192` | `11,460` |

*(ملاحظة: في تشغيل البوت الفعلي، المساران #26 و#42 تحوّلا إلى صافي سالب بعد خصم رسوم الأولوية الحية على Devnet البالغة ~`700,000` lamports، والمساران #11 و#14 نقصت لهما بعض الحسابات المشتقة على Devnet `DNEjX73i...`، بينما المسار **#24** حقق الشروط كاملة وتم تنفيذه على السلسلة).*

---

## 5. الإثبات الفعلي على السلسلة (On-Chain Proof — Devnet)

1. **إنشاء حسابات التوكن للمحفظة (`2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n`):**
   - WSOL ATA: `ApBJxqmrJVsLqdNVnnsZaPJTGrYR6awCz3tBq6z8K73E`
   - Token `96mmVbdM...` ATA: `FKSo4mSLZkDvpVEPPPhK7GTtzV1mg1iWG3sg7RPY7bHn`
   - Transaction: [`bzjJs2C8FZaMFnzShdFyG7MgUengDY7cjHvtymvUQFsnZFPwYqPf3YWJFVt6RfAxGncifnxTx3KfmsD9TAvz2Vm`](https://explorer.solana.com/tx/bzjJs2C8FZaMFnzShdFyG7MgUengDY7cjHvtymvUQFsnZFPwYqPf3YWJFVt6RfAxGncifnxTx3KfmsD9TAvz2Vm?cluster=devnet) (`finalized`, `err: None`)

2. **صفقة الأربيتراج المنفّذة والمؤكدة (`getTransaction`):**
   - Transaction: [`7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wkVpmZ4w9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA`](https://explorer.solana.com/tx/7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wkVpmZ4w9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA?cluster=devnet)
   - `slot`: `530093245` · `confirmationStatus`: `finalized` · `err`: `None`
   - `computeUnitsConsumed`: `127,260` (تقدير المحاكاة: `127,260`)
   - `preBalances[0]` $\to$ `postBalances[0]`: `4,998,486,050` $\to$ `4,997,781,050` (`-705,000` lamports رسوم شبكة + أولوية)
   - `preTokenAmount` $\to$ `postTokenAmount` لحساب WSOL للمحفظة: `0` $\to$ `3,663,935` raw (`+0.003663935 SOL`)
   - خزنة Kamino (`6jua9tk...` / reserve `5jKCbPg...`): `11,700,100,000` قبل $\to$ `11,700,100,000` بعد (قرض وسداد كامل في نفس المعاملة)
   - **صافي الربح النهائي المحقق:** $+3,663,935 - 705,000 = +2,958,935\text{ lamports}$ ($+0.002958935\text{ SOL}$)
   - في الدورة التالية (بوضع `shadow`) رصد البوت وحاكى فرصة متبقية على نفس الزوج: `loan_amount=8,192`, `gross_profit_raw=1,831,967`, `net_profit_raw=1,126,967` بعد `705,000` رسومًا (`127,080` CU).

---

## 6. أوامر التشغيل على Devnet والخطوات المتبقية قبل Mainnet

### أوامر التشغيل على Devnet
```powershell
# 1) فحص الإعدادات المقروءة بشكل آمن (مع إخفاء الأسرار)
$env:CONFIG_DUMP='true'; cargo run --locked -p bot --bin bot

# 2) فحص نقاط اتصال RPC للـ devnet فقط
cargo run --locked -p bot --bin bot -- --probe-rpc

# 3) تحديث اكتشاف المسارات وحساب الفرص على Devnet
cargo run --locked -p bot --bin scan_multi
Copy-Item -Path "$env:TEMP\solana-hft-multi-dex-scan.json" -Destination "data\devnet-inventory.json" -Force

# 4) تشغيل دورة واحدة للبوت على Devnet
cargo run --locked -p bot --bin bot -- --once
```

### المتطلبات البشرية/الخارجية المتبقية قبل Mainnet
1. تدوير الأسرار وتفعيل قواعد حماية الفروع وفحوصات CI على GitHub (`gitleaks`, `cargo-audit`, `cargo-deny`).
2. تجهيز خادم VPS، واشتراك RPC/Yellowstone/Jito خاص مدفوع، وتفعيل AWS KMS / Env signer بدون ملف مفاتيح على القرص في `MainnetBeta`.
3. تشغيل وضع `shadow` لمدة لا تقل عن 14 يومًا، ثم تجارب `canary` مقيدة وبموافقة خطية قبل تفعيل `ENABLE_LIVE_SUBMIT=true` على Mainnet.

---

## 7. سجل التحقق البرمجي

| الفحص | النتيجة |
|---|---|
| `cargo fmt --all -- --check` | ناجح (`exit code 0`) |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | ناجح (`exit code 0`، صفر تحذيرات) |
| `cargo test --workspace --locked` | ناجح (`exit code 0`، جميع الاختبارات والـ doctests ناجحة بدون أي فشل) |
| `audit_gate.py` (`cargo fmt --all -- --check`) | `STATUS: VERIFIED_PASS` |

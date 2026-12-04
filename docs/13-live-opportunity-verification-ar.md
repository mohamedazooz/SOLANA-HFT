# التحقق الحي: حساب الفرص والتسعير وصافي الربح (Live Opportunity Verification)

توثيق تنفيذ فعلي (read-only بالكامل) لمسار المحرك المطلق (docs/11 + docs/12) على
mainnet-beta: قراءة الحالة on-chain، اشتقاق التسعير من `active_id`/`bin_step`، حساب
منحنى صافي الربح الكامل لكل لوب عبر `apps/bot/examples/probe.rs`، ثم دورة محرك كاملة
بالفنل رباعي المراحل. **لا توجد أي مفاتيح أو RPC endpoints في هذا الملف — ممنوع
إضافتها.**

---

## 1. العناوين المتحقق منها on-chain (لا تعتمد على أي API خارجي)

كل العناوين التالية تحقق منها بقراءة `getAccountInfo` مباشرة (owner + mints + الحالة):

| الدور | العنوان | الإثبات on-chain |
| --- | --- | --- |
| Kamino kLend market (رئيسي) | `7u3HeHxYDLhnCoErrtycNokbQYbWGzLs6JSDqGAv5PfF` | owner `KLend2g3cP87ffoy8q1mQqGKjrxjC8boSyAYavgmjD`، ظهر في الـ ALT الفعلي للماركت |
| Kamino SOL reserve (مصدر القرض) | `d4A2prbA2whesmvHaL88BH6Ewn5N4bTSU2Ze8P6Bc4Q` | mint@128 = `So1111…11112`، `total_available_amount` ≈ 314,656 SOL |
| Kamino USDC reserve | `D6q6wuQSrifJKZYpR1M8R4YawnLDtDsMmWM1NbBmgJ59` | mint@128 = `EPjFWdd…Dt1v`، متاح ≈ 20.5M USDC |
| Meteora DLMM SOL/USDC (bin_step 4) | `5rCf1DM8LjKTw4YqhnoLcngyZYeNnQqztScTogYHAS6` | owner `LBUZKhRx…Pwxo`، token_x_mint@88 = SOL، token_y_mint@120 = USDC |
| Meteora DLMM SOL/USDC (bin_step 10) | `BGm1tav58oGcsQJehL9WXBFXF7D27vZsKefj4xJKD5Y` | نفس التحقق |
| Meteora DLMM SOL/USDC (bin_step 1) | `HTvjzsfX3yU6BUodCjZ5vZkUrAxMDTrBs3CJaq43ashR` | نفس التحقق |

**تحذير موثق:** بيانات أي API خارجي (Meteora/Jupiter/GeckoTerminal) قد تكون قديمة أو
خاطئة — أثناء هذا التحقق أعطت APIs عناوين mints لا تطابق الحالة on-chain لأزواج
نفسها. الحكم النهائي دائماً `getAccountInfo`. كما أن **لا يوجد pool Raydium CPMM
لـ SOL/USDC بسيولة جادة** (الـ CPMM الفعلي الوحيد TVL ≈ 53 دولار)، وأشهر pool
SOL/USDC (`58oQChx…LYQo2`) هو **AMM v4** (owner `675kPX9…1Mp8`) وهو غير مدعوم في
هذا الـ workspace — لذلك اللوبات الحية كلها DLMM×DLMM.

### إزاحة فك ترميز `LbPair` (مصدرها IDL الـ dlmm-sdk المقيد بالـ rev)

Account = 8 بايت anchor discriminator + `LbPair` (904 بايت إجمالاً). أهم الإزاحات:

| الحقل | الإزاحة | ملاحظة |
| --- | --- | --- |
| `base_factor` (StaticParameters) | 8..16 | أساس `base_fee` |
| `volatility_accumulator` (VariableParameters) | 40..48 | أساس `variable_fee` |
| `active_id` | 76..80 | i32 |
| `bin_step` | 80..82 | u16 |
| `token_x_mint` | 88..120 | |
| `token_y_mint` | 120..152 | |
| `reserve_x` / `reserve_y` | 152..184 / 184..216 | |

## 2. التسعير المشتق من الحالة الحية

`P(active) = (1 + bin_step/10000)^active_id` — USDC لكل SOL:

| Pool | bin_step | active_id (لحظة القراءة) | السعر USDC/SOL |
| --- | --- | --- | --- |
| bin_step 4 | 4 | -6598 | 13.994611 |
| bin_step 10 | 10 | -2640 | 13.994731 |
| bin_step 1 | 1 | -26392 | 14.000150 |

أقصى انتشار (spread) بين الثلاثة: **≈ 3.96 bps** — أقل من مجموع رسوم الرجلين +
رسوم القرض + التكاليف الثابتة، أي أن المرحلة 1 والمرحلة 3 في docs/12 ترفضان.

## 3. أوامر التشغيل (قراءة فقط)

```bash
cargo build --release --example probe -p bot
CONFIG_PATH=/path/to/config.json TAKE_COUNT=3 MAX_BIN_ARRAYS=4 CURVE=1 \
  ./target/release/examples/probe

cargo build --release -p bot
RUST_LOG=info ./target/release/bot --config /path/to/config.json --once
```

شكل اللوب في الـ config (تكرار بكل اتجاه لكل زوج pools):

```json
{
  "flash_reserve": "<Kamino SOL reserve>",
  "loan_mint": "So11111111111111111111111111111111111111112",
  "pool_a": "<DLMM pool>",
  "pool_b": "<DLMM pool>"
}
```

ملاحظات config إلزامية (غيرها إما يرفض أو يفسد المحاسبة):

- `loan_mint_raw_per_lamport = [1, 1]` للـ SOL: الـ raw هو الـ lamport نفسه.
  (قيمة `[1_000_000_000, 1]` تضخم التكاليف مليار مرة — خطأ موثق أثناء هذا التحقق
  وأصلح قبل استخلاص أي نتيجة.)
- `compute_unit_limit`/`max_compute_unit_price` تحدد تكلفة المرحلة 3 فعلياً:
  `priority = ceil(CU × price/1e6)`. القيم الافتراضية (1.4M CU × 5M µlam) تنتج 7,000,000 lamports = 0.007 SOL قبل الحد المطلق؛ وبما أن max_priority_fee_lamports الافتراضي 1,000,000 lamports، فالحد الفعلي الذي يمرره المحرك 0.001 SOL كحد أقصى
  تكلفة عليا، والقيم المجرّبة هنا: 200,000 CU × 100,000 µlam = 0.02 SOL.
- `risk.max_slot_skew = 1` مطلوب عملياً لأي دورة حية: الاكتشاف متعدد الجولات يخلط
  context slots، و`skew = 0` يرفض كل دورة برفض `snapshot incoherent: spread 1
  slots` (سلوك ملاحظ فعلياً في هذا التحقق).
- الـ probe لا يقرأ أي مفاتيح إطلاقاً؛ الـ bot في `read-only` يحتاج `wallet_pubkey`
  فقط لاشتقاق الـ ATAs.

## 4. نتائج المنحنى الكامل (CURVE=1) — اللقطة الحية

كل القيم raw (lamport لعملة القرض SOL). التكاليف الثابتة: 25,000 lamport
(5,000 base + 20,000 priority).

| لوب | أفضل حجم | gross | net | الملاحظة |
| --- | --- | --- | --- | --- |
| 0: step4 → step10 | 16 | -17 | -25,017 | gross سالب عند كل الأحجام |
| 1: step10 → step4 | 16 | -17 | -25,017 | إشكال عند 524,288: gross -1,092 |
| 2: step4 → step1 | 16 | -18 | -25,018 | سالب دائماً |
| 3: step1 → step4 | 16 | -17 | -25,017 | سالب دائماً |
| 4: step10 → step1 | 16 | -18 | -25,018 | أسوأ انحدار: -53M عند 2.1B |
| 5: step1 → step10 | 8,192 | -12 | -25,012 | أقل خسارة، ما زالت سالبة |

سلوك المنحنى عند الأحجام الكبيرة (مثال اللوب 1): عند قرض 2,147,483,648 lamport
(≈ 2.15 SOL) يكون `leg_b out ≈ 2,141,300,960` — الانزلاق عبر الـ bins المتتالية
يأكل الفرق كله. **الخلاصة: 0 فرص ربحية في هذه اللقطة** — الأسواق الثلاثة
متسعّرة داخلياً ضمن الرسوم، وهذا نتيجة صحيحة وليست خللاً.

## 5. دورة المحرك الكاملة (الفنل رباعي المراحل)

تشغيل `bot --once` في `read-only` بنفس الـ config:

- الاكتشاف اجلب bin arrays المجاورة + market + مints تلقائياً (account discovery).
- أحجام الكانديدات قُيمت (61 مرشحاً لكل لوب)، وأفضل خطة عبر بوابة المخاطر
  ورُفضت بالضبط بمنطق المرحلة 3:

```
risk rejection: net profit -25017 below threshold 10000
```

- مع `skew = 0` فشلت كل دورة بـ `snapshot incoherent: spread 1 slots` — راجع
  ملاحظات الـ config أعلاه.

## 6. الخلاصة الهندسية

1. المسار كامل ويعمل على الحالة الحية: fetch → coherent view → discovery →
   sizing → risk gate → (read-only) معالجة، بدون أي placeholder.
2. التحقق من أي عنوان يجب أن يكون on-chain؛ الـ APIs الخارجية اختيارية
   للاكتشاف فقط وليست مصدر الحقيقة.
3. في لحظة القياس، SOL/USDC على Meteora الثلاثة داخل هامش الرسوم — الفرصة
   الحقيقية تأتي مع تقلب لحظي حاد أو زوج أقل تنافساً؛ الآلة جاهزة وتمسكها
   لحظة ظهورها.

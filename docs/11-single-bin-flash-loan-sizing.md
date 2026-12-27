# Flash Loan x Single Bin (DLMM) — الحجم الأمثل للاقتراض

ملف الـ agent الإلزامي لاستراتيجية الأربتراج الذري الممول بـ Flash Loan بين
حوض AMM (`x·y=k`) و **بن واحدة** في DLMM (Meteora على Solana / Liquidity
Book على EVM). النطاق: الحجم الأمثل للاقتراض `Δ*` والقيد الذهبي للبن
الواحدة، والربط بالتنفيذ الفعلي في الكود.

هذه مواصفة هندسية، ليست برمجيات تداول جاهزة للإنتاج وليست ضمان ربح.

---

## 1. الفكرة الجوهرية

- **AMM تقليدي** (Raydium CPMM/Uniswap V2): منحنى `x·y = k` — كل شراء
  إضافي أغلى من الذي قبله (انزلاق مستمر).
- **Single Bin في DLMM**: سعر ثابت تماماً (Zero Slippage) طوال ما دُرج
  السعر ما زال فيه سيولة، لأن كل بن هي "سوق صغير بسعر ثابت" (constant
  sum). أول ما السيولة في الدُرج تُستهلك، ينتقل التنفيذ للدُرج التالي.

الـ Edge: مع الـ Flash Loan تُستلف المبلغ **المضبوط** الذي يشتري من الـ AMM
ويوقف الشراء عند نقطة تساوي السعرين (أو عند نفاد الدُرج)، ويُرد القرض
في نفس الـ Transaction.

المصدر الرسمي (Meteora DLMM Formulas): سيولة البن `L = P·x + y`، وسعر
البن `P_i = (1 + bin_step/10000)^i` بصيغة **Q64.64**، و`amount_out_Y =
floor(amount_in_X · P / 2^64)`. صفر أثر سعري داخل البن الواحدة بالضبط.

## 2. قراءة سيولة البن الواحدة

- الحالة on-chain: كل `BinArray` (70 بن في Meteora) يحتوي لكل بن
  `amount_x` و `amount_y` صريحين.
- توزيع السيولة:
  - بن فوق `active_id`: فيها Token X فقط.
  - بن تحت `active_id`: فيها Token Y فقط.
  - بن `active_id`: الوحيدة التي قد تحتوي X و Y معاً.
- أقصى إدخال يُفرّغ البن (مع رسم البن `f_bin`):
  - بيع X وأخذ Y (الهدف `amount_y`): `Δx_max_in = amount_y / (P_i·(1-f_bin))`
  - بيع Y وأخذ X (الهدف `amount_x`): `Δy_max_in = amount_x·P_i / (1-f_bin)`
- في هذا الريبو تُقرأ القيم من `bin_ladder_depth` (adapter Meteora):
  `marginal_rate` = سعر أول بن غير فارغ ككسر خام (num/den)، و
  `first_step_depth` = الإدخال الذي يُفرّغ أول بن غير فارغ.

## 3. الحجم الأمثل للاقتراض (Closed Form)

رجل AMM (احتياطيات `X_a, Y_a`، رسم `f_a`) ثم رجل بن واحد (سعر `P_b`، رسم
`f_b`)، وقرض بـ fee fraction `f_fl`:

1. `Δx = X_a·Δ·(1-f_a) / (Y_a + Δ·(1-f_a))`
2. `Y_out = Δx · P_b·(1-f_b)`
3. `Π(Δ) = Y_out − Δ·(1+f_fl) − C_gas+tip`

من `dΠ/dΔ = 0`:

```
Δ*_unc = ( sqrt( X_a·Y_a·P_b·(1-f_a)·(1-f_b) / (1+f_fl) ) − Y_a ) / (1-f_a)
```

**القيد الذهبي (Single-Bin Cap):** المبلغ الذي يُخرج من رجل AMM بالضبط
سيولة الهدف `B_in` (الإدخال الذي يُفرّغ البن):

```
Δ_drain = B_in·Y_a / ( (1-f_a)·(X_a − B_in) )
Δ*_final = min(Δ*_unc, Δ_drain)
```

- لو `Δ*_unc < سعة البن`: الـ AMM يصل سعر البن قبل أن تُفرّغ — خذ `Δ*_unc`.
- لو `Δ*_unc > سعة البن`: خياران:
  1. الاكتفاء بالبن الواحدة (أسرع في Compute Units، بلا خطر `InvalidBinArray`).
  2. لو استمر الربح في البن التالية: **Binary/Golden Section Search**
     على الدُرجات المتتالية (دالة piecewise، أقل من ~15 دورة في Rust).

**تحذير صريح (docs/04):** بعد حد البن الواحد، دالة الربح piecewise وليست
unimodal ولا smooth (حدود البن + الرسوم الديناميكية). الصيغة المغلقة هنا
صالحة **فقط داخل نطاق بن واحدة**؛ ما بعد الحد يُستكشف بالبحث الرقمي
المحدود في `optimizer::optimize_loan_amount`، لا بالصيغة المغلقة.

## 4. التنفيذ في هذا الريبو (Code Map)

| العنصر | الموقع | الدور |
| --- | --- | --- |
| `mul_u256` / `u256_mul_u128` / `u256_div_rem_u128` / `u256_div_to_u256` / `u256_div_u128` / `isqrt_u128` / `isqrt_u256` | `crates/arb-math/src/lib.rs` | حسابات 256-bit checked وجذر تربيعي صحيح (binary search، بلا استدلال تقارب) |
| `Fraction` / `AmmLeg` / `SingleBinLeg` / `SingleBinModel` / `optimal_single_bin_borrow` | `crates/arb-strategy/src/single_bin.rs` | الحل المغلق `Δ*_unc` و `Δ_drain` و `Δ*_final` كله بـ fixed-point صحيح |
| `PoolMechanism` (`Unknown/ConstantProduct/ConcentratedTick/ConcentratedRange/SingleBinLadder`) + `DexAdapter::mechanism` | `crates/arb-protocol-interface` | بوابة الصحة: الصيغة المغلقة تُطبق فقط على رجل CPMM × رجل DLMM |
| `FlashLoanSource::flash_fee_fraction` | `arb-protocol-interface` + `arb-kamino-klend` | قراءة `flash_loan_fee_sf/2^60` من حالة الـ reserve الحية (مع احترام sentinel التعطيل)، advisory فقط |
| `closed_form_single_bin_estimate` + `depth_sizing_hint` | `crates/arb-strategy/src/optimizer.rs` | `Δ*_final` يصبح الـ warm-start المفضل؛ fallback التقدير الخطي القديم؛ fallback نهائي = المجال العادي |

قواعد التنفيذ غير القابلة للتفاوض:
1. `optimal_single_bin_borrow` **advisory hint** وليس quote. الحجم النهائي
   يُقيَّم دائماً عبر `evaluate_loop` (اقتباسات protocol-exact) قبل التنفيذ.
2. كل الحسابات صحيحة integers بـ 256-bit intermediates؛ أي overflow أو
   مقام صفر أو مدخل منحل → `None` → fallback حتمي، بلا قيم افتراضية صامتة.
3. اتجاه التقريب موثق ومقصود: `Δ_drain` يُقرَّب لأسفل مرتين (وهو حد أدنى
   مقوَّم للإدخال اللازم لتصفية البن) فلا يمكنه تجاوز استيعاب البن أبداً.
4. رسوم الرجلين (`f_a`, `f_b`) ليست ضمن depth profiles، فتكون صفراً في
   الـ hint (مثل التقدير الخطي). رسوم الـ flash loan تُقرأ حية من الـ
   reserve. `None` هنا يعني unavailable ويمنع إنشاء الـ closed-form /
   segment-analytic hint؛ لا يتحول إلى نسبة صفرية. القرض المجاني المعروف
   فقط يُمثل بـ `Some((0, den))`. الرسوم الدقيقة تُحسب في `evaluate_loop`
   من الحالة الحية — ويُمنع hard-coding الرسوم الديناميكية (AGENTS #10).

## 5. الثغرات الهندسية (Senior Gotchas)

| النقطة | الخطر الخفي | الحل الهندسي الصحيح |
| --- | --- | --- |
| الرسوم المتغيرة (Dynamic Fee) | في Meteora DLMM الرسم = `base_fee` + `variable_fee` يزيد لحظياً مع `volatility_accumulator` (صيغة رسمية: `ceil(control·(V_a·bin_step)^2 / 1e11)`، سقف `MAX_FEE_RATE = 10%`، مخزنة بـ 1e9 precision) | لا تُقلَّد في الـ hint إطلاقاً؛ تُحسب من حالة الـ pool الحية داخل مسار الـ quote الرسمي (`commons` pinned rev) قبل أي حساب `Δ*` قابل للتنفيذ |
| حسابات Floating Point | `f64` يهدر كسور الـ Lamports وقد يخلّ مبلغ السداد ناقصاً 1 Lamport → فشل الـ Flash Loan كله | Fixed-Point Integer Math (`u128`/`U256`) و `price_x64` (Q64.64) في كل المسارات المالية |
| حماية الربح (Atomic Guard) | تغير السعر في نفس الـ Slot قبل التنفيذ = خسارة الرسوم | شرط داخل الـ Router Program: `require!(final_balance >= borrowed + fl_fee + min_profit)`، وإرسال عبر Jito Bundles ليكلف الـ Revert صفر SOL |
| اختيار مزود الـ Flash Loan | رسوم Aave (0.05%) تقتل الفرص ضيقة الهامش | على Solana: Kamino (رسوم لكل reserve، قابلة للقراءة الحية) أو Marginfi؛ على EVM: Balancer V2 أو Uniswap V3 Flash Swaps (0% رسم اقتراض منفصلة) |
| الـ BinArray المجاورة | خروج السعر لحظياً إلى BinArray أخرى → `InvalidBinArray` | إرسال الـ BinArray النشط والمجاورة (`-1, 0, +1`) كمفاتيح inline داخل Transaction v1. لا تُستخدم Address Lookup Tables. حد v1 هو 4096 بايت و64 عنواناً inline؛ تجاوز أي منهما يُرفض. حد 1232 يبقى لـ legacy/v0 ولإرسال base58 فقط |

## 6. الاختبارات (Evidence)

- `arb-math`: isqrt/u256 دقيق على الحدود (`u128::MAX`, `(2^128−1)²`,
  `U256::MAX`) + property tests (`floor(√n)² ≤ n < (floor(√n)+1)²`).
- `arb-strategy/single_bin`:
  - حساب يدوي صفر-رسوم: `X_a=1000, Y_a=500, r_b=1` → `Δ* = 207`
    (`sqrt(500000) = 707`)، ومطابقة brute-force للربح (دالة الربح
    المقربة لها هضبة حول القمة، فالمطابقة على قيمة الربح لا على الموضع).
  - حساب يدوي مع رسوم (`f_a=1/10, f_b=1/50, f_fl=1/100`) → `Δ* = 177`.
  - القيد الذهبي: `bin_out=10` → `Δ_drain = 5`، و `Δm(5) ≤ 10` (أمان الحد).
  - انتشار معكوس أو رسم متساوٍ للحافة → `None`.
  - property tests: مطابقة brute-force (±2 وحدة) و `mid_out ≤ bin_out`
    عند الحد على 256 حالة عشوائية.

## 7. ADR (مطلوب موافقة Architecture Owner — AGENTS #3)

تغييرات الواجهة المشتركة في هذا العمل:
1. `DexAdapter::mechanism(pool, view) -> PoolMechanism` بقيمة افتراضية
   `Unknown` (غير مكسور للأدapters القائمة).
2. `FlashLoanSource::flash_fee_fraction(reserve, view) -> Option<(u64,u64)>`
   بقيمة افتراضية `None`.
3. `arb-math`: دوال 256-bit عامة (`U256`, `mul_u256`, `u256_div_rem_u128`,
   `u256_div_to_u256`, `u256_div_u128`, `isqrt_u128`, `isqrt_u256`).

البدائل المرفوضة: توسيع `PoolDepth` بحقول رسم (يكسر دلالة profile الحالية
"بلا رسوم" في كل الـ adapters)، أو تطبيق الصيغة المغلقة بدون بوابة
الميكانيزم (غير صحيح رياضياً على CLMM كرجل أول).

## 8. حدود النموذج

- الرجلان تفترضان رسوم تداول صفراً في الـ hint (غير متاحة في depth
  profiles)، والتقدير يظل حدّياً أعلى تقريبياً يضبط البحث الرقمي.
- `absorbable_input`/`first_step_depth` لرجل DLMM تعتمد على BinArrays
  المحملة في الـ view (working set) — قد تقل عن السيولة الكلية للحوض.
- Token-2022 transfer fees و pool mode و collect-fee mode تُحسب فقط في
  مسار الاقتباس الفعلي، لا في هذا النموذج.


## Production principal selection (bounded exact-quote search)

The continuous/single-bin result is a candidate hint, never an execution quote.
Production two-leg sizing uses optimize_loan_amount_with_tip and the same
coherent SnapshotView for a bounded set of integer principals. Candidate
generation combines depth-aware bounds, the analytical estimate, segment and
pool-boundary candidates, an integer-only multiplicative global grid over the
full caller domain, reserved interval/structural candidate shares, and local
refinement. The global grid repeatedly splits the widest multiplicative
interval at its integer geometric midpoint; it is a bounded coverage mechanism,
not a proof that every integer amount was evaluated. Every evaluated principal is passed through the normal exact
evaluate_loop path; the winner is the highest checked net objective after
flash-loan, swap/Token-2022 effects, base network costs, and the size-dependent
Jito profit share.

The search deliberately does not assume the DLMM curve is unimodal: bin
boundaries, variable fees, and integer rounding can create discontinuities.
OPTIMIZER_CANDIDATES=0 selects a bounded adaptive loan-amount candidate
budget (clamped to 512); a positive value limits candidate principal amounts
inside one route's sizing search. The working `.env` sets both
OPTIMIZER_CANDIDATES and BORROW_OPTIMIZER_MAX_EVALUATIONS to 2048 for the
execution engine. The scanner has a separate SCAN_MAX_LOAN_SIZE_EVALUATIONS
budget, also set to 2048. Sizing ranks by exact net profit after all modeled
costs; landing probability remains an admission/route-ranking signal and does
not replace the maximum-net principal with a lower-profit EV winner. This is
separate from route scheduling: the scanner has one fair route queue and no
total route Exact Quote quota.
Reports include evaluated, infeasible, total-candidate, and skipped-by-budget
amount counts.
A result is only proven best within the generated candidate set when
candidate_set_fully_evaluated() is true; this is not a proof over every
integer in a very large raw-unit domain.

Measured-CU priority fees are still re-priced from the selected transaction's
actual simulation before admission. Because the CU consumption of alternate
principal candidates is not simulated individually, a different candidate
could have a different measured CU envelope. The post-simulation fee gate
therefore remains authoritative; future CU-aware re-optimization must
simulate alternate candidate instruction sets before claiming a global
maximum after candidate-specific compute costs.


### Multi-hop execution and scanner

The same exact-quote candidate search is used by the multi-hop executor:
route preselection uses a small, fixed budget per route, while the selected
route gets the configured full optimizer budget. Both passes use the
tip-aware dynamic-convergence scorer and the landing-EV score. The multi-hop
scanner uses the bounded exact route search as well, and reports the selected
candidate separately from optimal_loan_amount; the latter remains null
because a finite candidate set does not prove a global maximum over the full
integer interval.

A positive scanner candidate is eligible for simulation only when all cost
inputs can be valued. This is a candidate-level simulation gate, not a live
submission authorization.

# تقييم الفرصة بين المنصات (Cross-DEX Opportunity Evaluation) — القمع رباعي المراحل

ملف الـ agent الإلزامي لتقييم الفرص في الـ HFT. الفكرة المحورية: **فرق السعر
(Spread) لوحده فخ**. فرق 3% على سيولة 200 دولار يعطي 6 دولار إجمالي وتدفع 7 دولار
Jito Tip، بينما فرق 0.15% على سيولة عميقة قد يعطي 75 دولار صافي. التقييم النهائي
لأي فرصة هو القيمة المتوقعة:

$$\text{EV} = P(\text{land}) \times \Pi_{\text{net}}$$

هذه مواصفة هندسية، ليست برمجيات تداول جاهزة للإنتاج وليست ضمان ربح.

---

## 1. القمع رباعي المراحل (The 4-Stage Funnel)

أي فرصة تمر بالفلاتر بالترتيب؛ أي فرصة تسقط في فلتر تُرمى في الميكروثانية
اللي بعدها لتوفير CPU واللحاق بالـ Slot. أي فلتر لا يستطيع الحكم يُرجع
`Unknown` (يستمر للتقييم الدقيق) — **ممنوع التخمين** (docs/07).

### المرحلة 1: فلتر السعر الهامشي السريع (Marginal Price Filter)

قبل أي حساب أحجام أو Simulation، نقارن السعر الفعلي لأول وحدة بعد خصم رسوم
المنصتين والـ Flash Loan:

$$\frac{P_{\text{sell}} \cdot (1 - f_{\text{sell}})}{P_{\text{buy}} \cdot (1 + f_{\text{buy}})} > 1 + f_{\text{fl}}$$

- لو الناتج أقل من أو يساوي `1 + f_fl`: اُرمَ الفرصة فوراً (أقل من 100 نانوثانية).
- في Meteora DLMM يُدخل `variable_fee` اللحظي في `f` (docs/11 + docs/meteora)،
  وفي Raydium تُدخل رسوم الـ Pool الأساسية + أي رسوم بروتوكول.
- **أساس الصحة في هذا الريبو:** الـ `marginal_rate` في `PoolDepth` هو سعر هامشي
  **بدون رسوم** للخطوة الأولى، أي أنه **حد أعلى** للسعر المحقق. لذلك حكم
  `Reject` (فشل حتى الحد الأعلى في تجاوز `1 + f_fl`) **قاطع**: لا يوجد حجم
  مربح. حكم `Pass` ليس ضمان ربح — إنه ترخيص الانتقال للمرحلة 2.

**الكود:** `crates/arb-strategy/src/evaluation.rs` — `SpreadVerdict` +
`marginal_spread_filter(loop_def, dex, flash_fee, margin_bps, view)`.
- `flash_fee` تأتي حية من `FlashLoanSource::flash_fee_fraction` (Kamino يقرأ
  `flash_loan_fee_sf/2^60` من الـ Reserve الحي). `Some((0, den))` تعني
  رسماً صفرياً معروفاً؛ `None` تعني أن الرسم/حالة الـ Reserve غير متاحة،
  وبالتالي `Unknown` — وليست قرضاً مجانياً.
- الحساب كله 256-bit checked: `Pass` فقط إذا
  `ra_n·rb_n·ffd·10000 > (ffd+ffn)·ra_d·rb_d·(10000+margin)`.
- أي مدخل غير متاح (اتجاه، سعر هامشي، كسر فاسد) → `Unknown`.

### المرحلة 2: تقييم العمق والربح المطلق (Absolute Profit vs. ROI%)

نحسب الحجم الأمثل للاقتراض `Δ*` (docs/11 للصيغة المغلقة CPMM×Single-Bin، أو
بحث محدود بالمرشحين في `optimizer`) لنطلع **الربح الإجمالي المطلق** `Π_gross`.

**التقييم بالربح المطلق لا بنسبة ROI%**: تكلفة الـ Gas والمنافسة على الـ
Blockspace تُدفع بالـ Lamports لا بالنسبة المئوية. فرصة 2% على سيولة ضعيفة
(حجم أمثل 100$ → ربح 2$) تخسر أمام فرصة 0.15% على سيولة عميقة (حجم أمثل
50,000$ → ربح 75$).

**الكود:** `crates/arb-strategy/src/optimizer.rs` (`optimize_loan_amount`
يُقيّم المرشحين ويرتبهم بالصافي المطلق) + `crates/arb-strategy/src/single_bin.rs`
(`Δ*` التحليلي كـ warm-start advisory، docs/11). القيد: `evaluate_loop` بالأسعار
البروتوكول-الدقيقة هو الحكم النهائي على أي حجم.

### المرحلة 3: حسبة التكاليف الحقيقية (Net Profit Hurdle)

$$\Pi_{\text{net}} = \Pi_{\text{gross}} - \left( F_{\text{fl}} + F_{\text{token2022}} + C_{\text{priority}} + C_{\text{jito\_tip}} \right) > \text{Min\_Profit\_Floor}$$

| بند التكلفة | أين يُحسب بدقة في هذا الريبو |
| --- | --- |
| `F_fl` (رسوم القرض) | Kamino origination fee بت-ببت من الحالة الحية: `FlashLoanTerms.origination_fee` (arb-kamino-klend)، وتُخصم في `evaluate_loop`. |
| `F_token2022` (ضريبة التوكن) | تُدار في طبقة الـ adapters (arb-protocol-interface): امتدادات TransferFee غير المدعومة = رفض مطبع (docs/07)، والحساب داخل أسعار المحوّلات المدعومة. |
| `C_priority` | `arb_executor::priority_fee` يأخذ percentile من `getRecentPrioritizationFees` (micro-lamports/CU) ويحوّله إلى **إجمالي lamports** في v1 (ceil)، مع سقف `risk.max_priority_fee_lamports`؛ وإذا غاب المصدر يرجع إلى `max_compute_unit_price × compute_unit_limit`. |
| `C_jito_tip` | **المتغير الأهم:** بيتحسب ديناميكياً كنسبة من `Π_gross` (50–85% حسب سخونة الزوج) — `dynamic_tip_lamports`. |

**الـ Tip الديناميكي — لماذا إعادة التقييم مرة واحدة سليمة رياضياً:**
الـ tip تكلفة **ثابتة بالنسبة لـ Δ** (ثوابت لا تعتمد على الحجم عند الحجم
المختار)، والتكلفة الثابتة لا تُزيح موقع القيمة القصوى (argmax) لدالة الربح.
لذلك: نُشغّل الـ optimizer بـ tip = 0، ثم بعد اختيار الحجم نحسب
`tip = min(max_tip_lamports, floor(Π_gross_in_lamports · bps / 10000))`
ونعيد تقييم اللوب **بالضبط** عند نفس الحجم بالـ tip الحقيقي. الصافي المُبلَّغ
والـ tip المدفوع يبقيان متسقين دائماً.

- خطة خاسرة (`Π_gross <= 0`) تدفع tip = 0 (لا نبقعش على خسارة).
- خطة مربحة لا يمكن تقييم `Π_gross` بالـ lamports (`loan_mint_raw_per_lamport`
  مفقود/مُفسَد) → **رفض مطبع** `UnknownFeeInput` — تكلفة لا يمكن تقييمها لا
  تُهمَل أبداً (docs/07).
- الـ tip المُحسب يظل محكوماً بـ `risk.max_tip_lamports` دائماً.

**الـ config:** `StrategyConfig.jito_tip_profit_bps: Option<u16>` (`None` =
معطّل، validation `0..=10_000` في arb-config).

**الكود:** `evaluation.rs::dynamic_tip_lamports` + التوصيل في
`arb-executor/src/engine.rs::run_once` (بعد الـ optimizer، قبل الـ risk gate —
فيمر الصافي بعد الـ tip على `min_net_profit_raw` في `admit_only` تلقائياً).

**اختيار حساب الـ tip:** Jito يوصي باختيار واحد من الحسابات الثمانية عشوائياً
لتقليل التنازع على نفس الحساب. الـ engine بيختار بـ SplitMix64 على
`(slot, now_ns)` — عشوائي لكل دورة، بدون اعتماد على RNG خارجي وبدون f64.
حسابات الـ tip لا تُحل عبر ALT (وTransaction v1 أصلاً لا يدعم ALT).
التفاصيل والمصادر: `docs/15-execution-best-practices.md`.

### المرحلة 4: تقييم جودة التنفيذ (Execution Quality Score)

عند تساوي صافي فرصتين في نفس الـ Slot، نختار بالأعلى في **احتمالية النجاح
`P(land)`**. العوامل في هذا الريبو (كلها كسور مضبوطة في `[0,1]`):

1. **Hops و Compute Units:** فرصة Single-Bin×AMM (2 hops، ~120k CU) أفضل من
   فرصة تعدي على 5 TickArrays (>350k CU). الوكيل المضبوط هنا: عدد الـ حسابات
   المساعدة المتجاولة (bin/tick arrays) مقابل حد `max_bin_arrays_per_swap`.
2. **Feed Integrity:** accountSubscribe notifications arrive over WebSocket at
   confirmed commitment. slotSubscribe is a liveness signal only. Any disconnect,
   subscription error or queue overflow pauses evaluation and requires a full
   confirmed-HTTP snapshot rebuild before trading resumes. PubSub has no replay.
3. **سخونة الزوج (Pool Contention):** أزواج مثل SOL/USDC عليها مئات البوتات
   (90%+ من الربح كـ Tip). الوكيل: `contention_bps` يأتي من تيليمتري المنافسة
   الخاص بالمنادي — **لا يُخمَّن أبداً** داخل المكتبة.

$$P(\text{land}) = \frac{\text{max\_stale} - \text{age}}{\text{max\_stale}} \times \frac{\text{max\_aux} - \text{aux}}{\text{max\_aux}} \times \frac{10^4 - \text{contention}}{10^4}$$

(حاصل ضرب كسور **exact** مع اختزال GCD؛ متجاوز أي حد = `(0, 1)`؛ حدود مُفسَدة =
`None`.)

**المسار المقاس (production):** `arb_executor::landing::LandingTracker`
يبني `p_land` مُقاساً كـ EWMA مقسّم بحسب الـ fee المدفوع
(priority fee + tip). `LandingStatusSource` يقرأ `getSignatureStatuses`
للمعاملات المباشرة و`getBundleStatuses` للـ Jito bundles. لا يُعتمد الاحتمال
المقاس قبل `landing_min_samples`، وعندها فقط يُستخدم للترتيب؛ وإلا يرجع
الترتيب إلى `StrategyConfig.landing_prior_bps` كـ cold-start prior محافظ
(الافتراضي 2,500 bps، قابل للضبط). `LandingFactors` يظل heuristic API مستقلاً
للتقييم/الاختبار، وليس fallback الإنتاجي الافتراضي للبوت.

**الـ EV النهائي:** `expected_value(net_profit_raw, probability)` =
`floor(P × Π_net)` مع الحفاظ على الإشارة — القيم السالبة تستخدم
`-ceil(abs(net) × P)` حتى لا تُقرّب الخسارة نحو الصفر. يُرفض أي احتمال خارج
`[0,1]`. يُستخدم EV للترتيب بين أحجام القرض فقط، وليس كـ admission gate.

**الحدود الملزمة:**
- `landing_probability` composite تقديري deterministic للترتيب، وليس
  احتمالاً مُقاساً. لا يُستخدم كبوابة قبول أبداً؛ بوابة القبول الرسمية تبقى
  الـ risk gate (docs/07).
- بعد دفء `LandingTracker`، الـ EWMA المقاس بحسب (priority fee + tip)
  هو المرجع للترتيب؛ قبل ذلك يستخدم المحرك `landing_prior_bps` المحافظ.
- الـ optimizer يقيم لكل مرشح tip الخاص بحجمه واحتمال الهبوط داخل EV؛ ثم يعيد
  تسعير الخطة الفائزة بنفس tip قبل RiskGate لضمان تطابق ledger وmin-out.
- الـ EV ليس بوابة قبول؛ القبول يظل من `RiskGate` + `RiskLedger` (docs/07).
- التوصيل الحالي: `LandingFactors` + `expected_value` مكتبة عامة في
  `arb-strategy::evaluation`، والـ tracker المقاس في `arb-executor::landing`
  مع توصيله في `apps/bot` بعد الإرسال.

---

## 2. جدول Senior Gotchas (المرحلة 1–4)

| النقطة | الخطر الخفي | الحل الهندسي المُطبَّق |
| --- | --- | --- |
| الاعتماد على Spread الخام | فرق 3% على سيولة 200$ = ربح 6$ وتكلفة 7$ | القمع كله: فلتر هامشي → حجم أمثل → صافي بعد كل التكاليف → EV |
| tip ثابت مُحكَم (hard-coded) | إما حرق ربح (tip قليل → الـ Bundle بتاعك مش بيحطّ) أو دفع زائد | `jito_tip_profit_bps` ديناميكي كنسبة من `Π_gross` مع سقف `max_tip_lamports` |
| تجاهل landing probability أو tip أثناء sizing | قد يفوز حجم ذو ربح اسمي أعلى لكنه أقل احتمالاً للهبوط أو bid أعلى | scored optimizer يحسب tip وEV لكل مرشح، مع net profit tie-breaker ثم exact reprice للخطة الفائزة |
| كلفة التقييم | simulation على كل إشارة سعر يحرق الـ Slot | المرحلة 1 هي رفض حسابي بحت (4 ضربات 256-bit)، `Reject` يوفّر كل اللي بعده |
| WebSocket gap | Trading from stale state after a disconnect or missed notification | Health gate stops quoting; atomically resnapshot all tracked accounts over confirmed HTTP before resuming |
| تكلفة فشل غير صفرية | revert عادي بيدفع fees | الإرسال عبر Jito bundles يجعل كلفة الـ revert 0 SOL (طبقة arb-tx/executor) — باب التنفيذ الوحيد للإنتاج |
| تكلفة غير قابلة للتقييم | أخذ الـ tip في الإحصاء بقيمة صفرية صامتة | رفض مطبع `UnknownFeeInput`، لا إغفال (docs/07) |

## 3. Code Map

| الملف | الدور |
| --- | --- |
| `crates/arb-strategy/src/evaluation.rs` | `SpreadVerdict` + `marginal_spread_filter` (مرحلة 1)، `dynamic_tip_lamports` (مرحلة 3)، `LandingFactors`/`landing_probability`/`expected_value` (مرحلة 4 cold-start) |
| `crates/arb-executor/src/priority_fee.rs` | `PriorityFeeSource` + `estimate_priority_fee` (مرحلة 3: fee ديناميكي، v1 total + سقف) |
| `crates/arb-executor/src/landing.rs` | `LandingTracker` (EWMA مقاس بحسب fee bucket) + `LandingStatusSource` + `LandingStatus` (مرحلة 4 مقاسة) |
| `crates/arb-executor/src/metrics.rs` | عدادات/مقاييس Prometheus للدورات والفرص والإرسال والهبوط والرفض |
| `crates/arb-state/src/reconcile.rs` | مصالحة الحالة مع finalized RPC (`Divergence` + `ReconciliationReport`) |
| `crates/arb-strategy/src/risk.rs` | `RiskLedger` (خسارة يومية + معدل صفقات) + `RiskGate::admit_with_ledger` |
| `apps/bot/src/main.rs` | توصيل `getRecentPrioritizationFees` / `getSignatureStatuses` / `getBundleStatuses` / finalized reconcile / `/metrics` |
| `crates/arb-strategy/src/optimizer.rs` | مرحلة 2 للـ2-hop: بحث الحجم بالمرشحين + scored objective (EV ثم net profit) مع الحفاظ على واجهة max-net القديمة (`analytic_estimate` من docs/11 warm-start) |
| `crates/arb-executor/src/loop_eval.rs` | تجهيز EV للـ2-hop: dynamic tip + fee-bucketed `LandingTracker` / cold prior + signed `expected_value`; الـtip المقدر لا يُخصم مرتين عند إعادة التسعير |
| `crates/arb-strategy/src/graph.rs` | multi-hop scored sizing: `optimize_multi_hop_loan_amount_scored` و`converge_multi_hop_tip_with_sizing_scored` يختاران EV ثم net tie-breaker، مع إبقاء واجهات max-net القديمة للتوافق |
| `crates/arb-strategy/src/single_bin.rs` | `Δ*` التحليلي للـ CPMM×Single-Bin (advisory) |
| `crates/arb-protocol-interface/src/lib.rs` | `FlashLoanSource::flash_fee_fraction` (رسوم القرض الحية للمرحلة 1) |
| `crates/arb-kamino-klend/src/lib.rs` | قراءة `flash_loan_fee_sf` الحية من الـ Reserve |
| `crates/arb-config/src/lib.rs` | `StrategyConfig.jito_tip_profit_bps` + `landing_prior_bps` + Meteora bin-array bound validation |
| `crates/arb-executor/src/engine.rs::run_once` | التوصيل للـ2-hop: فلتر هامشي → scored optimizer (tip + measured/cold-prior EV) → exact reprice → risk gate |
| `crates/arb-executor/src/engine.rs::select_best_multi_hop_route` / `run_once_multi_hop` | اختيار المسار والـloan size بالـEV بعد priority fee والـdynamic tip؛ `net_profit_raw` يظل شرط الربحية والـRiskGate هو admission authority |

## 4. قواعد تنفيذ ملزمة

1. حكم `Reject` في المرحلة 1 قاطع فقط لأن الـ marginal rates حدود أعلى بدون
   رسوم؛ أي تغيير في دلالة `PoolDepth::marginal_rate` يلغي هذا الضمان ويستلزم
   إعادة نظر في الفلتر.
2. `Unknown` في أي مرحلة = استمرار للتقييم الدقيق، وليس رفضاً ولا قبولاً.
3. الـ tip لا يُدفع أبداً على خطة خاسرة، ولا يتجاوز `risk.max_tip_lamports`.
4. مرحلة 4 للترتيب فقط (advisory)؛ القبول النهائي من الـ risk gate (docs/07).

## 5. الاختبارات (دليل)

`crates/arb-strategy/src/evaluation.rs` (23 اختبار مكتبة + proptest للـ u256/isqrt في arb-math):
- فلتر هامشي: Pass لاتجاه مربح، Reject عند التعادل (par) وفوق، Reject بفعل رسوم
  القرض (spread 0.5% × قرض 1% = Reject)، Pass بقرض مجاني، margin bps، Unknown
  لسعر مفقود/كسر فاسد.
- tip ديناميكي: 50% من 100 lamports = 50، السقف عند 100، خطة خاسرة = 0، bps=0
  = 0، رفض مطبع لتقييم مفقود/bps > 10000.
- `P(land)`: حاصل ضرب exact مختزل ((3/4)·(6/8)·(0.8) = 9/20)، الكمال = 1/1،
  تجاوز حد = 0/1، حدود مُفسَدة = None.
- EV: floor مع الإشارة (P=0.54, net=1000 → 540؛ net=-100 × 2/3 → -67)،
  i128::MIN، P=0 → 0، مقام صفر أو P خارج [0,1] → None.
- ترتيب المرحلة 2→4: ربح صافي أكبر × احتمالية أعلى يتفوق على spread كبير
  المحتوى.

إضافات طبقة الإنتاج (اختبارات وحدة):
- `priority_fee`: nearest-rank percentile، تحويل micro-lamports/CU إلى إجمالي
  lamports بـ ceil، السقف، عينات فارغة، percentile غير صالح، CU = 0.
- `landing`: EWMA يتحرك نحو الملاحظات، fee bucket مع fallback للـ global،
  alpha = 100% يتتبع آخر نتيجة، حد `min_samples`.
- `risk::RiskLedger`: تراكم الخسارة اليومية وإعادة الضبط في اليوم التالي،
  نافذة معدل الصفقات 60 ثانية، تعطيل الحد بصفر، والتعافي من lock مسموم.
- `reconcile`: تطابق نفس الـ slot، اختلاف bytes، local متقدم على finalized،
  lag يتجاوز الحد، ومفاتيح ناقصة في الاتجاهين.
- `metrics`: أسماء/قيم Prometheus والعدادات/الـ gauges.

## 6. حدود النموذج

- الـ EV composite لا يقيس منافسة فعلية (لا mempool ولا telemetry داخل المكتبة)؛
  `contention_bps` مسؤولية المنادي.
- الـ `LandingTracker` المقاس يحتاج عينات دافئة لكل fee bucket؛ قبل
  `landing_min_samples` يرجع الترتيب إلى `landing_prior_bps` القابل للضبط.
  الحالة غير المعروفة (`Pending`/`NotFound`) لا تُعد هبوطاً.
- دفتر الخسارة اليومية يستخدم صافي الربح المخطط عند الهبوط والتكلفة الملتزم بها
  عند الفشل/الانتهاء، وليس فرق رصيد محفظة مُقاساً؛ هذا تقدير محافظ وليس
  reconciliation مالي كامل.
- الـ tip كنسبة من gross هو استراتيجية مزاد تبادلية؛ ضبط bps المثالي يتغير مع
  السوق وهو خارج نطاق هذا الريبو.
- إعادة تقييم اللوب بالـ tip تفترض بقاء نفس الـ view؛ تغيّر الحالة بين التقييمين
  يُكتشف ببوابات السلطة (staleness/coherence) وليس هنا.

# خطة الأداء والتوسع والخنق — SOLANA-HFT (2026-12-28)

> حالة: shadow/read-only فقط. لا live submission، لا مفاتيح إنتاجية، لا broadcast.
> مبنية على قياسات حية من جلستي تشغيل (انظر §1) وبحث أونلاين (§4).

## 1) نقاط الخنق المقاسة (The Choking Points)

| # | الخنق | الدليل المقاس | الشدة |
|---|-------|---------------|-------|
| B1 | حصص RPC / cooldown المزودين | تشغيل 1: 239/277 رفضاً بسبب `all providers cooling down`؛ تشغيل 2: 276. p95 quote ‏4.4s ثم 9.0s | 🔴 حرج |
| B2 | جلب snapshot متماسك (same-slot) | أغلب الرفوضات المتبقية `no HTTP provider produced a fresh coherent route snapshot` | 🔴 |
| B3 | بطء inventory refresh | محاولة MaxPages=6 بفلتر 250bps علّقت >32 دقيقة على صفحات Raydium/Kamino التسلسلية (retries + backoff) وأُوقفت يدوياً | 🟠 |
| B4 | فلترة فاتورة الرسوم | تغيّر `SCAN_MAX_POOL_FEE_BPS` من 250 إلى 30 قلّص الأحواض 412→346 رغم رفع الصفحات 3→6 | 🟠 |
| B5 | كلفة كل exact quote | sizing.production يستهلك ~150 تقييماً/مساراً (AdaptiveProd) مقابل ~13 لـgolden وحده | 🟡 |

## 2) ما طُبّق في هذه الجلسة (Applied)

### A) خوارزميات القياس (arb-strategy — segments.rs)
1. **Golden-section بدل ternary في مسار الإنتاج**: `search_breakpoints_with_completeness`
   يستخدم الآن `refine_open_interval_golden(left, right, MAX_TERNARY_STEPS=12, …)`.
   الربح: تضييق ×0.618 لكل تقييم جديد (إعادة استخدام نقطة داخلية) مقابل ×(2/3) لكل
   تقييمين في ternary — بنفس سقف 12 تقييماً في أسوأ حال. `refine_open_interval`
   باقية كـAPI للمقارنات والاختبارات.
2. **عينات هندسية log-spaced**: في `interval_interior_samples_into`، للفواصل ≥8×
   يُضاف probe عند `isqrt(lower·upper)` (جذر صحيح، بلا float) — يلتقط قمم الطرف
   الصغير التي تفوّتها الأرباع الخطية ¼/½/¾. نفس سقف `MAX_INTERVAL_SAMPLES=48`.
3. التحقق: `borrow_sizing_differential` ‏15/15 (oracle_500 + oracle_1000 ضد exhaustive،
   ‏missed_ge2=0) + ‏segments unit ‏17/17 + اختباران regression جديدان (ميزانية golden،
   العينة الهندسية). الأرقام المقاسة: DLMM-20bin‏: exhaustive ‏(908,+30)‏ = إنتاج ‏(908,+30).

### B) أداء الشبكة (scan_multi snapshot.rs)
- **انتظار محدود واحد عند cooldown الجماعي**: إذا كان كل المزودين في cooldown
  والأقصر ≤ `QUOTA_WAIT_CAP_MS=5s`، ننام حتى انقضائه (+10ms) ونعيد الاكتشاف مرة واحدة؛
  أطول من ذلك يبقى رفضاً سريعاً fail-closed. اختبار جديد:
  `min_snapshot_cooldown_reports_shortest_cooling_provider`.
- موجود أصلاً (لا تكرار): token-bucket لكل endpoint/method بعدّ آمن، cooldown + circuit
  counts، تدوير مزودين (`rotate_providers`)، تجميع `getMultipleAccounts` ‏≤100/طلب.

### C) التوسع (Inventory)
- حُدّث ملف `%TEMP%\solana-hft-multi-dex-inventory.json`: ‏`MaxPages=6`، ‏346 حوضاً،
  ‏14:27Z (كان 412 عند 00:38Z بفلتر رسوم 250bps). التقلّص العددي سببه فلتر الرسوم 30bps في
  `.env` الحالي لا الترقيم — رُصد كـB4، ويحتاج قرار مشغّل واعياً قبل أي توسيع شكلي.
- محاولة `fee=250, MaxPages=6` أُوقفت بعد >32 دقيقة (B3) وبقي الملف الأول سالماً.

## 3) خطة التوسع والأداء القادمة (Roadmap)

### المرحلة 1 — فك خنق RPC (أولوية قصوى)
- رفع حصة مزود مدفوع واحد على الأقل أو إضافة مزود مختلف تماماً (circuit-breaker
  بأسلوب: تبديل بعد 3 إخفاقات متتالية، ‏probe كل 30s — أسلوب موثق أونلاين §4).
- Token-bucket عند 80% من حد المزود الموثّق (موجود جزئياً عبر `QuotaPolicy`) +
  exponential backoff مع jitter (‏200ms×2^n بسقف 8s) — موجود جزئياً في snapshot، يُعمّم.
- قياس الهدف: `quote_rejected` بسبب cooldown < 20% من إعادة التقييم، وp95 quote < 2s.

### المرحلة 2 — توسيع التغطية بوعي
- قرار مشغّل صريح لفلتر الرسوم (30 مقابل 250bps) و`MaxPages` (6 مقابل exhaustive=0)؛
  التوسع الشكلي بلا قرار = ضجيج routes مرفوضة.
- تحويل جلب صفحات Raydium/Kamino التسلسلي إلى متوازٍ محدود (مثل Meteora في ps1)
  لمعالجة B3 قبل أي exhaustive.

### المرحلة 3 — خوارزميات إضافية (بعد قياس المرحلة 1)
- **Doubling (log-scale bracket) ثم golden** حول أفضل breakpoint عند غياب الأقواس
  (أسلوب v3-ring-sizer: ‏~25 quote) — يُضاف فقط داخل فاصل أحادي القمة، لا عبر كامل المجال
  متعدد القمم (DLMM bins).
- **Brent** كبديل عند توفر ميزانية تقييمات أكبر (parabolic interpolation أسرع تقارباً).
- **closed-form تحليلي** حيثما وُجد (CPMM الجذر التربيعي موجود أصلاً في
  `optimize_loan_amount_fast`) — القاعدة: القياس من عمق الحوض لا من سعة الاقتراض.

### المرحلة 4 — اقتصاديات الربحية (بلا اختراع)
- المعادلة المرجعية أونلاين: ‏`EV = p·gross − (base+priority) − p·(tip+flash+rent)`
  — تُطبّق فقط عندما تكون `p` (احتمال الهبوط) **مدخلة صراحة** من سجل هبوط حقيقي؛ هذا
  الريبو لا يملكها حالياً فلا تُخترع صيغة. الموجود: `net_profit_raw` بعد كل التكاليف +
  أرضية `min_profit`.
- Tip ديناميكي ككسر من الربح الإجمالي (α≈0.25–0.35 للعادي، بسقف) بدل مبلغ ثابت —
  بنية `resolve_dynamic_tip` موجودة؛ المعايرة تحتاج سجل landed/submitted فعلي.

## 4) مصادر البحث الأونلاين (2026-12-28)
- Kadafimuamar/optimal-arb-size — closed-form لـCPMM + ‏golden لرسوم غير متساوية؛
  القياس من العمق لا سعة الاقتراض: https://github.com/Kadafimuamar/optimal-arb-size
- Tycho arbitrage (DeepWiki) — Ternary مقابل GoldenSection (إعادة استخدام تقييم/خطوة):
  https://deepwiki.com/nonechuckX/tycho-arbitrage/6.2-optimization-algorithms
- reth-mev — binary/ternary/golden/brute حسب شكل المنحنى:
  https://github.com/AndreyMashukov/reth-mev/blob/main/README.md
- shinabaze/v3-ring-sizer — doubling ثم golden ‏(~25 quote):
  https://github.com/shinabaze/v3-ring-sizer
- staxs78/solana-costgate — بوابة EV بكل التكاليف (المُهمل منها يُدفع حتى عند الفشل):
  https://github.com/staxs78/solana-costgate
- TierZero (Jito tip optimization) — tip ككسر α من gross ‏(0.25–0.35) وسقف، لا ثابت:
  https://tierzero.dev/blog/solana-mev-bundle-jito-tip-optimization-strategy
- Helius rate limits — backoff ‏1s→مضاعفة→30s بسقف 5 محاولات، وحدود GPA منفصلة:
  https://www.helius.dev/docs/billing/rate-limits
- TierZero (RPC 429 handling) — token-bucket عند 80% + circuit-breaker بمسبار 30s:
  https://tierzero.dev/blog/solana-rpc-rate-limits-429-handling-trading-bots

## 5) نتائج القياس بعد التطبيق (تشغيل shadow ثانٍ، 20s watch)
- أكمل الـsizing ‏52 مساراً (مقابل 23 في التشغيل الأول، ‏30s watch) — مع تنبيه: تغيّر
  الـinventory في آن واحد (274 حوضاً بعد hygiene مقابل 331)، فلا تُنسب الزيادة كاملة للكود.
- ما زال `quote_rejected` مهيمناً (276 أغلبها snapshot/cooldown) — B1 لم يُحلّ؛ الانتظار
  المحدود يرفع p95 (4.4s→9.0s) مقابل إتمامات أكثر: مقايضة زمن/إنجاز مقصودة ومحدودة.
- فرص موجبة: **0** في التشغيلين. لا ادعاء ربح.

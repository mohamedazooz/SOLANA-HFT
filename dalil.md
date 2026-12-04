# دليل Discovery و Flash Sizing في SOLANA-HFT
> **تاريخ المراجعة:** 2026-12-04
> **المستودع:** `mohamedazooz/SOLANA-HFT`
> **الفرع المقترح للعمل:** `feat/discovery-flash-sizing-guide`
> **نقطة الأساس:** `origin/main` عند `6179fc5` (بعد دمج PR #19)
> **الغرض:** مرجع معماري وتعليمي وتنفيذي يشرح اكتشاف الـPools والمسارات والحسابات، ثم اختيار حجم قرض Flash Loan، وكيف نختبر أن النتيجة صحيحة.

---

## 1. الخلاصة التنفيذية

**Discovery و Flash Sizing ليسا بديلين لبعضهما.** كل واحد يحل سؤالًا مختلفًا:

- **Pool / Route Discovery:** ما هي الـPools الموجودة؟ وأي زوج منها يمكن أن يصنع دورة تداول مغلقة من العملة المقترضة إلى عملة وسيطة ثم العودة إلى العملة المقترضة؟
- **Account Discovery:** ما الحسابات الإضافية التي يحتاجها كل Pool كي نقرأ حالته ونحسب Quote صحيحًا ونبني Swap Instruction صحيحًا؟
- **Flash Sizing:** بعد التأكد من صحة المسار والحسابات والـSnapshot، ما مقدار القرض الذي يعطي أفضل نتيجة اقتصادية ضمن حدود السيولة والمخاطر؟

الترتيب الصحيح:

```text
Inventory Discovery
  -> On-chain Validation
  -> Route Construction
  -> Account-Closure Discovery
  -> Coherent Snapshot + WebSocket Monitoring
  -> Marginal Filter
  -> Bounded Exact-Quote Sizing
  -> Landing-aware Ranking
  -> Risk Admission
  -> Transaction Build / Simulation
```

**الاختيار المعتمد:**
1. استخدام Multi-DEX Scanner لاكتشاف المرشحين وبناء مسارات بين Meteora DLMM وRaydium CLMM/CPMM مع Kamino كـFlash-Loan source.
2. استخدام `MultiDexRouter` لاختيار الـAdapter حسب مالك حساب الـPool على السلسلة.
3. استخدام Discovery ديناميكي للحسابات المطلوبة والاختيارية، ثم تكوين Snapshot متسق.
4. الإبقاء على `optimize_loan_amount_scored` في محرك التنفيذ؛ فهو يجمع مرشحين عالميين وحدود Bin/Tick وتقديرات تحليلية ثم يعيد تقييم المرشحين بــExact Quotes.
5. استخدام Expected Value واحتمال الهبوط لترتيب المرشحين في محرك التنفيذ، مع بقاء صافي الربح المحافظ وبوابات المخاطر شرطًا للقبول.
6. عدم استخدام ملف BAMOS الحالي كمحرك إنتاج؛ أجزاء منه مجرد Scaffold غير مكتمل وغير موصول.

---

## 2. المصطلحات ببساطة

| المصطلح | معناه |
|---|---|
| Pool | سوق تداول بين Mintين داخل بروتوكول DEX |
| Mint | تعريف العملة على Solana |
| Route | تسلسل Pools يحوّل العملة المقترضة ثم يعيدها |
| Two-pool loop | قرض X، ثم X→Y في Pool A، ثم Y→X في Pool B |
| Account closure | كل الحسابات التي يحتاجها Quote أو Instruction للمسار |
| Bootstrap accounts | أقل مجموعة حسابات نحتاجها كي نبدأ اكتشاف الحسابات التابعة |
| Required account | غيابه يمنع تكوين Snapshot أو Quote صحيح |
| Optional account | قد لا يكون موجودًا أو مطلوبًا في كل حالة؛ يضم فقط عندما يكون متاحًا وصالحًا |
| Snapshot | مجموعة حسابات مأخوذة من حالة سلسلة متناسقة ومقيدة بحدود Slot/Staleness |
| Exact quote | ناتج محاكاة Swap على بيانات البروتوكول الفعلية، بوحدات Integer |
| Depth boundary | مقدار إدخال يصل إلى حد Bin أو Tick أو انتقال سيولة |
| Flash sizing | تجربة أحجام قرض متعددة واختيار أفضل حجم وفق هدف محدد |
| Landing probability | تقدير احتمالية أن تصل المعاملة إلى السلسلة ضمن ظروف الرسوم الحالية |
| Net profit | الربح بعد السداد وكل التكاليف الخارجية المحسوبة مرة واحدة |

### مثال مبسط

لدينا:
- Flash Loan بقيمة 100,000 وحدة من X.
- Pool A يحوّل X إلى Y.
- Pool B يعيد Y إلى X.
- يجب أن تكون كمية X النهائية أكبر من أصل القرض ورسومه وتكاليف المعاملة حتى توجد فرصة اقتصادية.

لا يكفي أن يكون سعر Pool A أفضل من Pool B على الشاشة؛ يجب أن نحسب الكمية التي ستخرج بعد المرور في السيولة والرسوم الفعلية، ثم نخصم تكلفة القرض والمعاملة.

---

## 3. الفصل بين أنواع Discovery

### 3.1 اكتشاف الـPools والـInventory

هذه المرحلة تجيب عن: **ما الأسواق التي يمكن فحصها؟**

في تنفيذ الـMulti-DEX Scanner:

- Mainnet: تُستخدم قوائم/واجهات Inventory الرسمية كبداية لجمع عناوين المرشحين.
- Devnet: يوجد مسار اكتشاف باستخدام `getProgramAccounts` مع فلاتر Program/Discriminator/Layout.
- بعد جلب العناوين، لا نثق في القائمة وحدها؛ نقرأ الحسابات من RPC ونتحقق من Owner Program وبيانات Pool وMint pairs.
- Kamino reserves تُفحص منفصلة لتحديد الأصول التي يمكن اقتراضها فعليًا.
- يتم بناء دورات من Pool A وPool B يشتركان في Mint وسيطة، مع وجود Reserve صالح للعملة المقترضة.

**مهم:** REST inventory API هو فهرس اكتشاف وليس مصدر الحقيقة النهائي. الحساب الموجود على السلسلة ومالكه ومحتواه هما ما يحددان صلاحية المرشح.

### 3.2 اكتشاف المسارات Routes

المسار الحالي في هذا النطاق هو دورة من Poolين:

```text
Flash Reserve (X)
      |
      v
Pool A: X -> Y
      |
      v
Pool B: Y -> X
      |
      v
Repay Reserve (X)
```

قواعد بناء المرشح:
1. يجب أن يكون Mint القرض طرفًا في Pool A.
2. يجب أن تكون العملة الوسيطة هي الطرف الآخر في Pool A.
3. يجب أن يكون Mint الوسيط طرفًا في Pool B.
4. يجب أن يكون Mint القرض طرفًا في Pool B أيضًا.
5. يجب وجود Flash Reserve نشط وسيولته قابلة للاقتراض.
6. لا نقبل Pool مكررًا في طرفي المسار.
7. لا نخلط بين الرموز المتشابهة بالاسم؛ المقارنة تتم باستخدام Pubkey.

الـScanner يعطي أولوية للمسارات العابرة بين DEXs، لكنه لا يلغي مسارات DEX الواحد؛ فقد تكون فرصة داخل بروتوكول واحد صالحة أيضًا.

**خارج النطاق الحالي:** المسارات ذات ثلاثة Pools أو أكثر ليست مثبتة كمسار إنتاجي في هذا التنفيذ. لا نضيفها قبل تصميم نموذج تقييم عام واختبارات تركيب/سداد لكل عدد من الأرجل.

### 3.3 اكتشاف الحسابات التابعة Account Discovery

هذه المرحلة تجيب عن: **ما الحسابات التي يحتاجها الـAdapter كي يقرأ Pool ويحسب Quote؟**

تبدأ من Bootstrap يضم عادة:
- Flash Reserve.
- Loan Mint.
- Pool A.
- Pool B.

ثم:
1. يحدد المحرك Mintين كل Pool.
2. يحسب اتجاه Swap لكل Pool.
3. يستدعي `discover_account_keys` لكل Pool.
4. يجمع Required وOptional.
5. يزيل التكرار ويرتب المفاتيح.
6. يكوّن Snapshot من الحسابات المطلوبة والمتاحة من الاختيارية.
7. يعيد Discovery على الـSnapshot الجديد.
8. يتوقف عندما تصبح مجموعة المفاتيح ثابتة (Fixpoint).
9. إذا لم تصل المجموعة إلى Fixpoint ضمن عدد الجولات المحدد، يرفض تكوين View جزئي.

هذا السلوك مهم لأن اكتشاف الحسابات قد يكون متدرجًا: قراءة Pool تكشف Bin Arrays أو Tick Arrays أو Bitmap Extension لم تكن ضمن Bootstrap الأولي.

### 3.4 دور MultiDexRouter

`crates/arb-protocol-interface/src/router.rs`

الـRouter لا يكتشف Pools بنفسه ولا يتصل بالـRPC. وظيفته اختيار Adapter مناسب لكل Pool اعتمادًا على `owner` المسجل في Snapshot.

مثال:
- Owner يطابق برنامج Meteora → Meteora Adapter.
- Owner يطابق Raydium CLMM → CLMM Adapter.
- Owner يطابق Raydium CPMM → CPMM Adapter.
- Owner غير معروف → رفض صريح، وليس تخمين Adapter.

نفس قاعدة الاختيار يجب أن تستخدم في:
- `pool_mints`
- `discover_account_keys`
- `quote_exact_in`
- `depth_profile`
- `build_swap_instruction`

وبذلك لا نحسب Quote ببروتوكول ثم نبني Instruction ببروتوكول مختلف.

---

## 4. تدفق البيانات والـWebSocket

### 4.1 لماذا WebSocket ليس Snapshot؟

إشعار `accountSubscribe` يخبرنا أن حسابًا معينًا تغير، لكنه لا يعطينا لقطة ذرية لكل حسابات المسار. لذلك:

- WebSocket هو **Trigger** لتحديد الحسابات/المسارات المتأثرة.
- RPC snapshot هو **مصدر الحالة المتناسقة** التي نعيد عليها حساب الـQuote.
- لا نخلط Slot إشعار حساب واحد مع Slots حسابات أخرى وكأنها Snapshot واحدة.

### 4.2 التسلسل الصحيح

```text
Start
  -> Load initial inventory
  -> Validate pool/reserve accounts on-chain
  -> Build route candidates
  -> Discover each route's account closure
  -> Fetch a coherent snapshot
  -> Subscribe to account keys over WebSocket
  -> Receive account update
  -> Mark only affected routes dirty
  -> Refresh dirty route from RPC
  -> Verify snapshot slot coherence and staleness
  -> Re-quote and re-rank
```

### 4.3 حدود RPC والـBatching

عند تجاوز Account Closure حد الحسابات في طلب واحد:
- تُقسم المفاتيح إلى دفعات لا تتجاوز حد RPC لكل طلب.
- يجب أن تتطابق Context Slots لكل الدفعات.
- إذا اختلفت Slots، لا نركّب Snapshot هجينًا؛ نعيد المحاولة أو نرفض المسار.
- Clock يجب أن يكون جزءًا من مجموعة البيانات التي نستخدمها عند الحاجة إلى حسابات Epoch/Time-sensitive مثل رسوم Token-2022 وDynamic Fees.

### 4.4 WebSocket Sharding

عندما يزيد عدد الحسابات:
- نوزع الاشتراكات على عدة WebSocket connections.
- حجم كل Shard إعداد تشغيلي وليس افتراضًا ثابتًا لكل مزود.
- فشل اتصال واحد يجب أن يظهر كحالة Feed غير سليمة.
- بعد Reconnect نعيد المصالحة/التحديث للحسابات والمسارات؛ لا نفترض أن PubSub أعاد كل الأحداث التي فاتتنا.
- لا نسمح بتشغيل Quote على State غير مؤكدة.

---

## 5. اكتشاف الحسابات حسب البروتوكول

### 5.1 Meteora DLMM

أهم الحسابات/المعلومات التي قد تدخل في Quote:
- LB Pair.
- Bin Arrays في اتجاه Swap.
- Bitmap Extension عند الحاجة.
- Mint X وMint Y.
- Token vaults.
- Clock.
- Token-2022 mint extension state إذا كانت العملة تستخدمه.
- حسابات إضافية عند وجود Limit Orders أو Transfer Hooks بحسب نوع العملية.

DLMM ليس Pool ثابت العمق مثل CPMM؛ السيولة موزعة على Bins. حجم الإدخال قد يمر على Bin واحد أو عدة Bins، ورسومه المتغيرة قد تتغير مع حركة السعر/Volatility.

يجب أن يطابق اكتشاف Bin Arrays اتجاه Swap:
- X → Y يختلف عن Y → X.
- لا نختار Bin Arrays عشوائيًا من حول السعر فقط.
- إذا أشار الـQuote إلى عدم كفاية Bin Arrays، نوسع المجموعة في اتجاه Swap ثم نعيد Snapshot وQuote.

### 5.2 Raydium CLMM

أهم الحسابات:
- Pool State.
- AmmConfig.
- Tick Arrays التي يغطي ترتيبها مسار السعر المتوقع.
- TickArrayBitmapExtension عند الحاجة.
- Observation/Oracle والحسابات المطلوبة من إصدار البرنامج.
- Mint/Vault accounts.
- Clock/Epoch عندما تؤثر على رسوم أو قيود.

في CLMM، السيولة تتغير عند عبور Tick مهيأ؛ لذلك لا يصح استخدام معدل سعر ثابت عبر عدة Ticks. يجب أن يحاكي Quote حركة السعر والسيولة والرسوم عبر Tick Arrays الصحيحة.

### 5.3 Raydium CPMM

المطلوب عادة:
- Pool State.
- AmmConfig أو إعداد الرسوم المطلوب حسب إصدار البرنامج.
- Vaults.
- Mints وبرامج Token.
- Observation/authority/PDA الحسابات اللازمة لبناء Swap Instruction.

CPMM لا يستخدم Tick Arrays مثل CLMM ولا Bin Arrays مثل DLMM. لا يجوز تعميم حسابات بروتوكول على بروتوكول آخر.

### 5.4 Kamino kLend

Kamino هنا مصدر القرض وليس DEX swap leg:
- Reserve account.
- Liquidity mint/vault state.
- Oracle/market state عند الحاجة.
- رسوم Origination وقيود الاقتراض.
- حالة توفر السيولة والـBorrow Limit.

يجب أن تكون رسوم القرض جزءًا من Repayment، وألا تُخصم مرة ثانية من الربح.

---

## 6. Flash Sizing: ما الخوارزمية الفعلية؟

### 6.1 الهدف الاقتصادي

لكل حجم قرض (A):

[
	ext{gross}(A)=	ext{final output}(A)-	ext{flash repayment}(A)
]

[
	ext{net}(A)=	ext{gross}(A)-	ext{external transaction costs}(A)
]

الـExternal Costs تشمل حسب المسار:
- Base transaction fee.
- Priority fee.
- Jito tip إذا كان الإرسال Bundle.
- تحويل تكلفة Lamports إلى وحدة Mint القرض بمعامل معلوم ومحافظ.

رسوم DEX ورسوم Token-2022 تدخل في Quote/Output الفعلي، ورسوم Flash Loan تدخل في Repayment. لا تخصم أيًا منها مرتين.

### 6.2 المسار الإنتاجي الموجود على main

الملف:
`crates/arb-strategy/src/optimizer.rs`

الدوال الأساسية:
- `optimize_loan_amount`: واجهة محافظة هدفها تعظيم صافي الربح.
- `optimize_loan_amount_scored`: البحث نفسه مع دالة Score يحددها المستدعي.
- `SizingBounds`: الحد الأدنى والأقصى لحجم القرض.
- `ScoredSizingOptions`: حدود البحث وميزانيته والتكاليف والهدف.
- `SizingReport`: الخطة المختارة، عدد المرشحين، غير القابلين للتنفيذ، المرشحين المتجاوزين للميزانية، الوقت والتقدير التحليلي.

محرك التنفيذ في:
`crates/arb-executor/src/engine.rs`

يستخدم `optimize_loan_amount_scored` ويقيّم المرشح وفق Expected Value المرتبط باحتمال الهبوط وتكلفة الـTip، ثم يستخدم صافي الربح المحافظ كـTie-breaker.

**الفرق المهم:**
- Expected Value يساعد في ترتيب المرشحين حسب احتمال نجاح التنفيذ.
- Net Profit وRisk Gate يظلان ضروريين لقبول المعاملة.
- لا يعني Score أعلى أن المعاملة آمنة أو مربحة فعليًا بعد التنفيذ.

### 6.3 كيف يبني الـOptimizer المرشحين؟

البحث ليس Binary Search أو Ternary Search على المجال كله؛ لأن دالة الربح قد لا تكون ناعمة أو أحادية القمة.

الـOptimizer يجمع:

1. **Global candidates:** نقاط البداية والنهاية، سلم هندسي، وشبكة خطية تغطي مجال القرض.
2. **Analytic estimate:** تقدير رياضي أولي مثل Closed-Form Single-Bin أو Price Equalization.
3. **Segment analytic candidates:** تقديرات داخل القطاعات التي تفصلها حدود السيولة.
4. **Boundary candidates:** نقاط قبل/عند/بعد حدود Bin أو Tick.
5. **Local refinement:** تحسين محلي حول أفضل نقطة وجدها البحث حتى تنتهي الميزانية أو لا يظهر تحسن.

كل نقطة مرشحة تمر في النهاية إلى `evaluate_loop` الذي ينفذ Quotes البروتوكولات الفعلية على Snapshot واحد.

التقدير التحليلي **ليس Quote**. هو فقط طريقة لتحديد نقاط تستحق التجربة.

### 6.4 لماذا حدود Bin/Tick مهمة؟

لنفترض أن أول Bin يتحمل حتى 10,000 وحدة إدخال، والـBin التالي له سعر ورسوم/سيولة مختلفان. قد يكون الربح عند 9,999 أفضل بكثير أو أسوأ من 10,001. شبكة خطية واسعة قد تتخطى هذه النقطة.

لذلك يضيف الـOptimizer جوار الحدود:
- (B-1)
- (B)
- (B+1)

ويضيف أحيانًا منتصف القطاع بين حدين. كل هذه النقاط يعاد تسعيرها بــExact Quote؛ لا نعتمد على الحد وحده.

في Raydium CLMM نفس الفكرة تنطبق على انتقالات Tick والسيولة عند Tick initialized.

### 6.5 حدود السيولة

- حدود السيولة في DLMM/CLMM ذات الطبيعة المتقطعة قد تعطي حدودًا فعلية لمجموعة الحسابات الحالية.
- احتياطي CPMM ليس حدًا أقصى صارمًا لحجم الإدخال؛ منحنى CPMM asymptotic.
- لذلك لا يستخدم الـOptimizer Reserve-in الخاص بـCPMM كحد اقتراض نهائي.
- أي تقدير من Leg B يُحوّل إلى حجم قرض تقريبي فقط؛ يبقى مرشحًا يعاد Quote له.
- إذا كانت بيانات العمق غير معروفة أو غير مكتملة، يجب ألا تتحول إلى حد صارم خاطئ.

### 6.6 هل يضمن أفضل حجم عالمي؟

لا. النتيجة الحالية هي **أفضل مرشح تم العثور عليه ضمن ميزانية البحث**، وليست برهانًا رياضيًا على Global Optimum في كل حالة.

سبب ذلك:
- عدد Exact Quote evaluations محدود بــ`max_candidates`.
- السيولة والرسوم تتغير عند حدود منفصلة.
- قد توجد قمة ضيقة لم تدخل ضمن المرشحين.
- قد تنتهي ميزانية البحث قبل استكشاف كل المناطق.

لذلك يجب تسجيل:
- `evaluated`
- `infeasible`
- `skipped_by_budget`
- `total_candidates`
- `elapsed_ns`
- `depth_capped_max`
- `analytic_estimate`

وعند ارتفاع `skipped_by_budget` أو تغير السعر/الرسوم بشدة، نحتاج ميزانية أكبر أو إعادة بحث، لا ادعاء أن الحجم مثالي.

---

## 7. BAMOS: ما المكتمل وما غير المكتمل؟

الملف:
`crates/arb-strategy/src/bamos.rs`

الملف يحتوي تصميمًا مقترحًا باسم Boundary-Aware Multi-Objective Search، لكنه في النسخة التي راجعناها:
- غير مُصدّر من `crates/arb-strategy/src/lib.rs` (لا يوجد `pub mod bamos`).
- لا يستدعيه محرك التنفيذ.
- `optimize_bamos()` ترجع `None` دائمًا.
- `adaptive_interval_search()` ترجع `Vec::new()` دائمًا.
- `dlmm_boundary_candidates` و`clmm_boundary_candidates` helpers تجريبية، ولا تمثل وحدها مسحًا دقيقًا لكل Bin/Tick.

إذًا **لا نعتبر BAMOS محركًا فعالًا** ولا نستخدمه لاتخاذ قرارات تداول. الموجود الإنتاجي هو المنطق المطبق داخل `optimizer.rs`، الذي يحتوي بالفعل على توليد مرشحين Boundary-aware وتقييم Exact Quote.

قبل توصيل BAMOS مستقبلًا يجب:
1. تحديد واجهة evaluator حقيقية لكل من Approximate وExact.
2. إثبات أن Approximate لا يرفض مرشحًا قد يكون مربحًا (لا False Negative غير مبرر).
3. تنفيذ تقسيم قطاعات صحيح من حدود البروتوكول، وليس مضاعفات هندسية عامة فقط.
4. تنفيذ Adaptive refinement بميزانية واضحة.
5. إرجاع OptimalityClass صادق، وعدم استخدام ProvenGlobalOptimum بلا برهان.
6. مقارنة النتائج مع Exhaustive Search على Domains صغيرة في الاختبارات.
7. ربطه بالمحرك بعد إثبات parity، لا قبل ذلك.

---

## 8. أين يوجد كل جزء في الكود؟

| المسار | المسؤولية |
|---|---|
| `apps/bot/src/scanner/scan_multi.rs` | Multi-DEX inventory, route candidates, live monitoring, exact quote diagnostics |
| `apps/bot/src/bin/scan_multi.rs` | Binary مستقل لتشغيل Scanner |
| `apps/bot/examples/scan_multi.rs` | مثال تشغيل/تشخيص Scanner |
| `apps/bot/scripts/scan_multi.ps1` | تشغيل/إعداد Scanner على Windows |
| `apps/bot/src/main.rs` | Bot runtime، استقبال أحداث WebSocket، جلب الحسابات الجديدة، دورة التقييم |
| `crates/arb-executor/src/engine.rs` | Account discovery fixpoint، Snapshot، Spread filter، sizing، بناء مسار التنفيذ |
| `crates/arb-protocol-interface/src/router.rs` | MultiDexRouter وتوجيه استدعاءات البروتوكول |
| `crates/arb-protocol-interface/src/lib.rs` | واجهات DexAdapter وDiscoveredKeys وPoolDepth |
| `crates/arb-meteora-dlmm/src/lib.rs` | Meteora DLMM decode/discovery/quote/instruction |
| `crates/arb-raydium/src/clmm.rs` | Raydium CLMM account discovery/quote/instruction |
| `crates/arb-raydium/src/cpmm.rs` | Raydium CPMM account discovery/quote/instruction |
| `crates/arb-kamino-klend/src/lib.rs` | Flash-loan adapter |
| `crates/arb-strategy/src/optimizer.rs` | Bounded/Scored/Boundary-aware Flash Sizing |
| `crates/arb-strategy/src/single_bin.rs` | Closed-form model لحالة AMM + Single Bin |
| `crates/arb-strategy/src/evaluation.rs` | Expected-value / execution-quality helpers |
| `crates/arb-strategy/src/lib.rs` | تركيب دورة التداول واحتساب الربح والتكاليف |
| `crates/arb-ingestion/src/data_feed.rs` | WebSocket events، account batches، connection events |
| `crates/arb-state/src/lib.rs` | Account Store وSnapshot coherence/state validation |
| `crates/arb-tx/src/lib.rs` | تركيب Flash Loan + Swap A + Swap B ومعاملة v1 |

### تنبيه معماري

Scanner المستقل لا يعني تلقائيًا أن كل مسار مكتشف أصبح جزءًا من قائمة التداول الحية داخل Bot runtime. يجب أن نثبت صراحةً:
- كيف تُنشر Route Registry؟
- كيف تُحوّل Candidate إلى `ArbLoop`؟
- كيف تُدار دورة حياة المسار عند إزالة Pool أو إيقافه؟
- كيف نمنع تكرار المسارات؟
- كيف نربط حسابات كل مسار باشتراكات WebSocket؟
- كيف نمنع التنفيذ على مسار لم يجتز quote + simulation gates؟

إلى أن يتم ذلك، نتعامل مع Scanner كخدمة اكتشاف/مراقبة/تشخيص مستقلة، ومحرك التنفيذ يتعامل مع المسارات التي تم تهيئتها له.

---

## 9. التحقق والاختبارات المطلوبة

### 9.1 اختبارات Unit

**Discovery**
- Pool account owner غير معروف → رفض.
- Pool لا يحتوي Loan Mint → رفض.
- Pool A وPool B لا يشتركان في Mid Mint → رفض.
- Required account مفقود → لا Snapshot جزئي.
- Optional account غير موجود → لا يضاف بلا تحقق.
- Discovery لا يصل إلى Fixpoint → رفض آمن.
- حسابات مكررة → Dedup.
- اتجاه X→Y وY→X يختار Bin/Tick Arrays الصحيحة.

**WebSocket**
- Account updates تحفظ ترتيبها.
- AccountBatch لا يعبر Disconnect/Connect boundary.
- إعادة الاتصال تؤدي إلى إعادة مصالحة.
- الحدث لا يحول Slot إشعار منفرد إلى Snapshot Slot جماعي.
- الاشتراكات الجديدة تتم بعد جلب الحسابات المكتشفة والتحقق منها.

**Flash Sizing**
- min/max bounds صحيحة.
- candidate budget صفر → خطأ.
- endpoints محفوظة.
- boundaries تضيف الجوار الصحيح.
- duplicate candidates تزال.
- كل مرشح صالح يعاد Quote له.
- كل مرشح غير صالح يسجل Infeasible.
- Score tie-breaker يعمل بشكل حتمي.
- local refinement يتحرك حول أفضل نقطة جديدة، لا حول نقطة قديمة.
- Exhaustive Search على مجال صغير يختبر جودة candidate strategy.
- لا يُدّعى Global Optimum إذا انتهت ميزانية البحث.

### 9.2 اختبارات Integration

1. Meteora DLMM → Meteora DLMM.
2. Meteora DLMM → Raydium CPMM.
3. Raydium CPMM → Meteora DLMM.
4. Raydium CLMM → Meteora DLMM.
5. Raydium CLMM → Raydium CPMM.
6. اتجاهات Swap العكسية.
7. Token-2022 transfer fees وEpoch changes.
8. Raydium dynamic fees عند حدود filter/decay/tick spacing.
9. Account closure أكبر من 100 حساب.
10. Snapshot batches بــContext Slots متساوية ومختلفة.
11. WebSocket reconnect وroute dirtying.
12. Quote parity مع SDK الرسمي لكل DEX.

### 9.3 أوامر التحقق

من جذر المستودع:

```powershell
cargo fmt --all -- --check
git diff --check
cargo check --locked --workspace
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

اختبارات موجهة عند تعديل Scanner/Discovery:

```powershell
cargo test --locked -p arb-ingestion
cargo test --locked -p arb-protocol-interface
cargo test --locked -p arb-meteora-dlmm
cargo test --locked -p arb-raydium
cargo test --locked -p bot --bin scan_multi
```

اختبارات sizing:

```powershell
cargo test --locked -p arb-strategy
cargo test --locked -p arb-executor
```

قد تختلف أسماء binary/test targets حسب `Cargo.toml`; استخدم `cargo metadata --no-deps` و`cargo test -p <package> -- --list` للتحقق قبل اعتماد الأمر.

### 9.4 Devnet release gates

لا نعتبر نجاح WebSocket Smoke إثباتًا لصحة Quote أو ربحية التداول.

نحتاج إثباتًا منفصلًا لـ:
- اكتشاف Pools فعلية على Devnet.
- حسابات Meteora Bin Arrays وRaydium Tick Arrays.
- مقارنة amounts/fees مع SDK الرسمي على نفس account bytes والـClock.
- حسابات Kamino Reserve ممولة وقابلة للاقتراض.
- بناء Flash Loan + Swap + Swap.
- Simulation فعلي للرسالة النهائية غير الموقعة.
- التأكد من أن Simulation لا يقرأ مفاتيح خاصة ولا يوقع ولا يرسل.
- إعادة التقييم بعد تغيرات WebSocket متتابعة.
- عدم تسجيل ربح محقق دون Finalized transaction reconciliation.

---

## 10. خطة التنفيذ المقترحة

### P0 — Discovery صحيح وآمن
- دمج/تثبيت Multi-DEX Scanner في فرع مبني على main.
- إثبات Inventory لكل DEX مع on-chain owner/layout validation.
- إثبات route graph ورفض المسارات غير المغلقة.
- إثبات dynamic account closure وrequired/optional semantics.
- إثبات coherent snapshot وWebSocket sharding/reconnect.
- إضافة Metrics لأعداد Pools/Routes/Accounts/Rejected reasons.

### P1 — Sizing صحيح وقابل للتفسير
- إبقاء `optimize_loan_amount_scored` هو محرك sizing الفعلي.
- مراجعة candidate priority وتوزيع الميزانية على global/analytic/boundary points.
- إضافة Exhaustive oracle tests لمجالات صغيرة.
- تسجيل سبب رفض كل مرشح ومدة كل مرحلة.
- التأكد أن tip/priority fee/loan repayment تدخل مرة واحدة.
- إضافة adaptive budget based on boundary density بعد وجود benchmark يثبت فائدته.

### P2 — SDK parity وSimulation
- Raydium SDK V2 quote parity (CLMM + CPMM).
- Meteora Rust commons/TS SDK quote parity.
- Token-2022 + Epoch + transfer-hook paths.
- Devnet simulation للمسار النهائي.
- اختبار stale snapshot وslot drift وreconnect.
- منع Live Submit حتى اكتمال جميع بوابات الإنتاج.

### P3 — تحسين الأداء
- قياس زمن Discovery/Fetch/Quote/Sizing/Build/Simulation.
- استخدام Criterion أو profiling قبل أي optimization.
- تجنب إعادة فك الحسابات أو إعادة Quote عند ثبات Snapshot.
- Cache مفهرس بالـPubkey مع invalidation عند WS update.
- ضبط Shard size وcandidate budget بناء على قياس وليس تخمين.

---

## 11. أمثلة ومشاريع Open Source مرجعية

### Meteora DLMM SDK
المشروع الرسمي: https://github.com/MeteoraAg/dlmm-sdk

مراجع مهمة:
- Rust integration library: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- TypeScript SDK reference: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/typescript-sdk/reference.mdx
- Program account model: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/program/accounts.mdx

**اقتباس قصير من الوثائق الرسمية:** “Fetch fresh state before quoting.”

المغزى: لا تستخدم Quote قديمًا بعد تغير active bin أو fee state أو bin liquidity أو Clock.

Meteora Rust helpers توضح كيف يتم:
- اختيار Bin Arrays في اتجاه Swap.
- استخدام Bitmap Extension.
- حساب Exact-In وExact-Out.
- احتساب Base/Variable Fees.
- احتساب Token-2022 transfer fees.
- رفض Transfer Hooks أو امتدادات لا يمكن تمثيلها بدقة دون الحسابات الإضافية المطلوبة.

### Raydium SDK V2 وCLMM Program
- SDK V2: https://github.com/raydium-io/raydium-sdk-V2
- CLMM on-chain program: https://github.com/raydium-io/raydium-clmm
- CLMM docs: https://github.com/raydium-io/raydium-docs-v1/tree/main/products/clmm

**اقتباس قصير من مرجع Raydium CLMM:** “Callers pass a ranked list of tick arrays covering the expected swap walk.”

المغزى: اختيار Tick Arrays جزء من صحة Quote وInstruction، وليس مجرد قائمة حسابات ثابتة.

نستخدم Raydium كمصدر مرجعي للتحقق من:
- Pool State وAmmConfig.
- Tick Array traversal.
- Liquidity net عند عبور Tick.
- Dynamic Fee state.
- ترتيب remaining accounts.
- مقارنة Quote Rust مع SDK V2 على نفس المدخلات.

### Orca Whirlpools
- Repository: https://github.com/orca-so/whirlpools
- Rust SDK: https://github.com/orca-so/whirlpools/tree/main/rust-sdk
- Swap implementation reference: https://github.com/orca-so/whirlpools/blob/main/rust-sdk/whirlpool/src/swap.rs

نستفيد منه كنموذج مفتوح المصدر لتنظيم:
- Tick Array discovery.
- Quote math المنفصل عن RPC.
- Token-2022 transfer fee handling.
- الفصل بين client/account decoding/core quote.

لا ننسخ حساباته أو PDA seeds إلى Raydium؛ نستفيد من البنية والفصل بين المسؤوليات فقط.

### Jupiter Swap API / Metis
- Official docs: https://github.com/jup-ag/docs/tree/main/swap
- API overview: https://github.com/jup-ag/docs/blob/main/swap/index.mdx

Jupiter يوضح قيمة فصل اختيار المسار عن بناء/إرسال المعاملة. لكن هذا المشروع يحتاج Quote محليًا وتحكمًا مباشرًا في Flash Loan composition وWebSocket state؛ لذلك لا نفترض أن API خارجي يحل محل البروتوكول Adapters أو Snapshot validation.

### Raydium SDK API inventory

Raydium SDK V2 يوضح جلب Pool List وPool Info بالـIDs أو Mints. يمكن استخدام API كفهرس أولي، لكن يجب تأكيد الحسابات على السلسلة قبل إدخالها في Candidate graph.

---

## 12. الاقتباسات والمصادر: كيف نستخدمها دون نسخ عشوائي؟

الاقتباسات أعلاه قصيرة ومحددة، والغرض منها توضيح مبدأ هندسي. التنفيذ يجب أن يستند إلى:
1. الحسابات والـIDL والـprogram behavior الفعلي.
2. نسخة SDK مثبتة ومحددة في المشروع.
3. Unit tests وfixtures.
4. Differential tests بين Rust implementation والـofficial SDK.
5. Simulation على Devnet عند توافر حسابات اختبار مناسبة.

لا ننقل كودًا من مشروع آخر دون مراجعة License والاعتمادات ونسخ SDK. لا نعتبر وصف GitHub أو README إثباتًا لصحة الحسابات المالية.

---

## 13. المخاطر التي لا يجوز تجاهلها

- **Stale state:** Quote من حسابات قديمة قد يبدو مربحًا لكنه لا يمثل حالة السلسلة.
- **Mixed-slot snapshots:** دمج دفعات من Slots مختلفة يخلق حالة لم توجد على السلسلة.
- **Incomplete account closure:** حساب Bin/Tick ناقص يؤدي إلى Quote خاطئ أو فشل Instruction.
- **Wrong token program:** Token-2022 ليس مطابقًا دائمًا لـSPL Token الكلاسيكي.
- **Dynamic fees:** الرسوم قد تتغير حسب Clock/Volatility/تحديثات Tick أو Bin.
- **Wrong loan mint valuation:** لا تقارن ربحًا بوحدة Mint بتكلفة Lamports دون سعر تحويل موثوق.
- **Double-counted fees:** رسوم الـDEX والـFlash Loan والتكاليف الخارجية يجب أن تدخل مرة واحدة.
- **Landing probability prior:** أي Prior بارد ليس معدل نجاح مقاسًا.
- **Simulation ≠ landing:** نجاح Simulation لا يضمن إدراج المعاملة أو ربحها.
- **No positive opportunity:** عدم العثور على فرصة موجبة نتيجة صحيحة، وليس سببًا لخفض بوابات الربح.

---

## 14. حالة العمل عند كتابة هذا الدليل

هذه الحالة تخص فرع العمل المعزول، وليست إعلانًا أن كل شيء مدمج في `main`:

- PR #19 مدمج في `main` عند commit `6179fc5`، ويحتوي Scored Sizing وLanding-aware ranking وWebSocket batching.
- PR #20 ما زال مفتوحًا في GitHub عند بداية هذه الجولة، والـGitHub API أبلغ أن الفرع غير قابل للدمج مباشرة.
- تم إنشاء فرع عمل جديد من `origin/main` باسم `feat/discovery-flash-sizing-guide` حتى لا نلمس تغييرات المستخدم المحلية في مجلدات العمل الأخرى.
- تم دمج فرع Scanner داخل هذا الـworktree فقط، وظهرت تعارضات في:
  - `crates/arb-ingestion/src/data_feed.rs`
  - `crates/arb-strategy/tests/composition.rs`
- تم حل التعارضين بجمع اختبارات WebSocket batching مع اختبارات URL redaction، وجمع imports الخاصة باختبارات composition من الطرفين.
- اجتاز `cargo fmt --all` و`git diff --check` بعد حل التعارض.
- اختبارات Rust المستهدفة قيد التحقق؛ لا تسجل نجاحها حتى يظهر Exit Code ونتيجة الاختبارات كاملة.
- لم يتم إنشاء PR جديد أو Push أو Merge إلى main أثناء إعداد هذا الدليل.
- لا توجد معاملة Mainnet موقعة أو مرسلة كجزء من هذا العمل.

### الملفات التي لا يجوز إدخالها في Commit
- `.env` وأي ملفات إعداد حقيقية تحتوي RPC/WS credentials.
- `working_keys_env_filtered.txt` أو أي keypair/private key.
- ملفات Logs محلية أو ملفات ZIP/TAR أو مخرجات مؤقتة.
- مفاتيح الاختبار الخاصة أو payer secret.
- أي بيانات اعتماد موجودة في مسارات محلية.

---

## 15. القرار النهائي

**الـDiscovery يقرر أين نبحث وما الحسابات التي نحتاجها. والـFlash Sizing يقرر كم نقترض بعد أن تصبح بيانات المسار موثوقة.**

التركيبة الموصى بها:

| المرحلة | التنفيذ المعتمد |
|---|---|
| Pool Inventory | Multi-DEX Scanner |
| Route Candidates | Two-pool closed-loop graph |
| Protocol dispatch | MultiDexRouter |
| Account Discovery | Protocol-specific `discover_account_keys` |
| State updates | WebSocket events |
| Coherent state | RPC snapshots + slot validation |
| Early rejection | Marginal spread filter |
| Candidate generation | Global + analytic + Bin/Tick boundaries |
| Exact evaluation | `evaluate_loop` + protocol exact quotes |
| Candidate objective | Landing-aware EV + conservative net-profit tie-break |
| Final admission | RiskGate + min-net-profit + transaction constraints |
| Final verification | Unsigned Devnet simulation + reconciliation |

لا نختار بين Discovery وSizing؛ نربطهما في Pipeline واحد، ونضع لكل مرحلة عقدًا واضحًا واختبارات تثبت أنها لا تمرر بيانات ناقصة أو نتيجة اقتصادية مضللة.


## 16. تنفيذ إضافي داخل Route Discovery

تمت إضافة حماية في `apps/bot/src/scanner/scan_multi.rs` داخل `build_candidates`:

- إذا ظهر نفس Pool مرتين في Inventory، لا نسمح بتكوين Route يستخدم نفس Pubkey كـPool A وPool B.
- أضيف Regression Test باسم `ignores_duplicate_rows_for_the_same_pool`.
- السبب: بعض مصادر Inventory قد تعيد صفوفًا مكررة؛ إزالة التكرار موجودة في مسار التشغيل، لكن بناء المرشحين يجب أن يبقى آمنًا حتى لو استُخدم منفردًا أو وصلته بيانات غير منقحة.

هذا Guard صغير لكنه يحمي شرطًا أساسيًا في الـArbitrage Loop: يجب أن تكون الأرجل Poolين مختلفين فعلًا.


## 17. توضيح مصدر Inventory على Mainnet

للدقة عند تتبع الكود:
- `apps/bot/scripts/scan_multi.ps1` هو الذي يجلب صفحات Meteora DLMM وRaydium pools وKamino markets/reserves عبر REST، مع Retry وPagination.
- السكربت يكتب ملف JSON مؤقتًا في مجلد TEMP، ثم يمرر مساره عبر `SCAN_INVENTORY_FILE`.
- Rust binary `apps/bot/src/bin/scan_multi.rs` / `apps/bot/src/scanner/scan_multi.rs` يقرأ ملف Inventory هذا، ثم يتحقق من الحسابات على السلسلة ويقيّم المسارات.
- في Devnet، مسار الاكتشاف مختلف: `discover_devnet_inventory` يستخدم `getProgramAccounts` المفلتر ثم يتحقق من Owner/Discriminator/Layout.

إذًا REST لا ينفذ Quote ولا يثبت أن Pool صالح. هو فقط يملأ قائمة مرشحين أولية؛ صلاحية الحسابات والـQuote تأتي من بيانات on-chain والـAdapters.

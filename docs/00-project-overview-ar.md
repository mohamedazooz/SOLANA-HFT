# مقدمة المشروع

هدفنا بناء محرك Arbitrage ذري بلغة Rust يبدأ بحالة محددة وقابلة للاختبار: دورة بين حوضين Meteora DLMM باستخدام Kamino KLend Flash Loan.

المسار:
`Borrow(A) → Pool 1: A→B → Pool 2: B→A → Repay(A)`

كل التعليمات تكون داخل Solana transaction واحدة وفق قواعد Kamino الحالية. فشل أي تعليمة يؤدي إلى rollback لتغييرات الحالة، لكن رسوم المعاملة قد تُخصم.

لا نقيس الفرصة من السعر الظاهر فقط. يجب احتساب Bin traversal، ورسوم DLMM المتغيرة، ورسوم Token-2022، ورسوم Kamino، ورسوم الشبكة والأولوية والإكرامية وأثر الانزلاق.

نبدأ من القاعدة: أنواع البيانات والحسابات، ثم ingestion/state، ثم Meteora adapter، ثم quote parity، ثم optimizer، ثم Kamino، ثم transaction/simulation، وأخيراً shadow mode. لا نبدأ بالتنفيذ الحقيقي قبل اجتياز بوابات الإنتاج.

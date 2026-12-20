# قياس حي على Devnet — 2026-12-20

**النطاق الأول:** قراءة + `simulateTransaction` فقط.  
**متابعة 2026-12-20 بعد طلب فتح ATA:** Devnet فقط. فُتحت حسابات mintات القياس المحدودة، أُعيدت المحاكاة، أُرسلت صفقة فلاش واحدة، ثم أُغلقت الحسابات التي فُتحت في هذا التمرير. Mainnet مرفوض. فتح كل mintات كل المسارات رُفض لأنه غير محدود.  
**المجموعة:** Raydium CPMM، Raydium CLMM، Meteora DLMM، Kamino flash.  
**المصدر:** `SOLANA-HFT` على الشجرة المحلية المتسخة، HEAD `ac23ca362c6c91a155d081fe79569877e780b474`، الفرع `main` متأخر 5 عن `origin/main`. لم يُعمل pull.  
**RPC:** `DEVNET_RPC_HTTP_URL` على المضيف `devnet.helius-rpc.com` مع fallback عام. المفتاح لم يُطبع.  
**الدافع العام للمحاكاة:** `2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n`  
**الملفات الخام المحلية (gitignored تحت `/data/`):**  
`data/measurements/devnet-cu-probe-2026-12-20.json`  
`data/measurements/devnet-kamino-probe-2026-12-20.jsonl`  
`data/measurements/devnet-cu-probe-cpmm-2026-12-20.json`  
`data/measurements/devnet-cu-probe-dlmm-2026-12-20.json`

هذا القياس ليس إثبات ربح، وليس تنفيذًا على السلسلة، وليس قياس mainnet.

## 1. إثبات الاتصال الحي

| الفحص | النتيجة |
| --- | --- |
| `getHealth` | `ok` |
| `getSlot` confirmed عند البداية | `535095749` |
| `getSlot` confirmed عند نهاية القياس | `535099207` |
| رصيد الدافع | `4,997,776,050` lamports عند slot `535095759` |
| KLend `KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD` | موجود وexecutable |
| Meteora DLMM `LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo` | موجود وexecutable |
| Raydium CLMM Devnet `DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH` | موجود وexecutable |
| Raydium CPMM Devnet `DRaycpLY18LhpbydsBWbVJtxpNv9oXPgjRSfpF2bWpYb` | موجود وexecutable |

حسابات التوكن الحية للدافع عند slot `535096527`:

- WSOL `So11111111111111111111111111111111111111112` → ATA `ApBJxqmrJVsLqdNVnnsZaPJTGrYR6awCz3tBq6z8K73E` برصيد `3,663,935`
- `96mmVbdMphYdqCf3z37uXih7zjHQRCAV6oxJxYiYqhzh` → ATA `FKSo4mSLZkDvpVEPPPhK7GTtzV1mg1iWG3sg7RPY7bHn` برصيد `0`
- لا يوجد ATA لـ `USDCoctVLVnvTXBEuP9s8hntucdJokbo17RwHuNXemT`
- Token-2022: صفر حسابات

## 2. جرد Devnet الحي

من stderr الخاص بـ `cu_probe` حوالي 11:25–11:35 بتوقيت القاهرة:

| المرحلة | العدد |
| --- | ---: |
| Meteora DLMM LbPair | 12,992 |
| Raydium CLMM PoolState الممسوح | 4,456 ثم 4,462 |
| Raydium CLMM بعد فلتر المخزون | 2,416 ثم 2,419 |
| Raydium CPMM PoolState | 15,984 |
| Kamino Reserve | 382 |
| مرشحو المسارين | 193,960 |
| Kamino active_reserves | 202 |
| Kamino price_ready_mints | 1 |
| Kamino stale_or_zero_price_reserves | 181 |
| Kamino inactive_or_disabled | 180 |

فلتر السيولة أجّل فحص الخزائن: `pools_to_check=4437` فوق السقف `1000`، لذلك بقيت كل المجمعات غير متحققة مسبقًا.

## 3. رسم فلاش Kamino الحي

الأمر: `scan_multi kamino-probe` مع `SOLANA_CLUSTER=devnet` و`ENABLE_LIVE_SUBMIT=false` و`SIGNER_BACKEND=disabled`.

| البند | القيمة |
| --- | --- |
| احتياطيات مكتشفة | 382 |
| eligible | 202 |
| quoted | 179 |
| decode_failed | 0 |
| quote_rejections | 23 |
| fee_mismatches | 0 |
| instruction_mismatches | 0 |
| `reserve_flash_loan_fee_sf` على الـ 179 المتحققة | **0** |
| `minimum_flash_loan_fee_sf` المحلي | `11529215046069` |
| `effective_flash_loan_fee_sf` بعد الأرضية المحلية | `11529215046069` |
| رسوم المحوّل لعينة `1,000,000` | `10` |
| رسوم المحوّل لعينة `100,000` | `1` |

احتياطي تسعير WSOL `5jKCbPgqtJXbWfwi5zERhSmK16jrGuXdkicYekk1maVF` عند slot `535096793`: السيولة المتاحة `12,900,100,000`، الرسم الحي `0`، الرسم النموذجي بعد الأرضية لعينة مليون = `10`.

هذا يؤكد أن الرسم الحي على هذه الاحتياطيات المتحققة هو صفر، وأن رقم السداد في `cu_probe` يأتي من الأرضية المحلية `max(live, floor)` وليس من رسم بروتوكول 0.001% مكتوب على الحساب.

رفض الـ 23 شمل Token-2022: transfer hook، permanent delegate، Pausable، ScaledUiAmount، وحسابات default-state غير المهيأة.

## 4. CLMM — اقتباس مقابل لقطة حية، ثم محاكاة

أول 8 مرشحين كانوا نفس زوج CLMM مع احتياطيات Kamino مختلفة:

- `FXAXqgjNK6JVzVV2frumKTEuxC8hTEUhVTJTRhMMwLmM` → `8kFMCxmchmHLNnt3TP1wxNdh2iPedibVYftkEfqeRmDd`
- القرض: WSOL، الوسيط: `USDCoctVLVnvTXBEuP9s8hntucdJokbo17RwHuNXemT`
- `loan_amount=262144`، `total_repayment=262147`، `net_profit_raw=30331`
- الحالة الاقتباسية: `positive_candidate_requires_simulation`

المحاكاة فشلت في الثمانية كلها:

- `units_consumed` بين `45119` و`46183`
- الخطأ: `InstructionError [1, Custom 3012]`
- السجل: `output_token_account` / `AccountNotInitialized`
- KLend borrow استهلك حوالي `37561`–`38625` CU ثم نجح
- Raydium CLMM `SwapV2` استهلك `7558` CU ثم فشل
- تسوية رصيد ATA: `unavailable_account_balance` لأن الحساب الوسيط غير موجود
- حجم الرسالة v1: `1333` بايت
- `transaction_submitted=false`

اقتباس CLMM الإيجابي **لم يُؤكد** على السلسلة ولا بالمحاكاة الكاملة.

## 5. CPMM — اقتباس ومحاكاة بادئة

أول محاولة جرد CPMM فشلت على RPC: `error decoding response body` ثم `error sending request`. أُعيدت المحاولة ونجحت.

من 24 زوجًا فريدًا:

- عدة مسارات رُفضت قبل التحجيم: `marginal spread rejects the route before sizing`
- 8 مسارات وصلت للمحاكاة وكلها فشلت `Custom 3012` على `output_token_account`
- CU الفاشلة: `44006`–`44229`
- CPMM `SwapBaseInput` استهلك `6872` أو `7093` CU ثم توقف
- KLend borrow حوالي `37134`–`37137` CU
- أمثلة اقتباس غير مؤكدة: قرض `1048576` / سداد `1048586` / ربح نموذجي `126062` على `5Eu2G2...`/`F72Aih...`

لم تُقس CU لسواب CPMM مكتمل لأن ATA الوسيط غير موجود، ولم يُنشأ الحساب لأن الإنشاء يتطلب معاملة موقّعة.

رقم Raydium المنشور سابقًا لحوالي 23,000 CU يخص mainnet بتاريخ 2026-09-09. هذا القياس لا يستبدله.

## 6. DLMM — اقتباس ومحاكاة

من 24 مرشحًا:

- بعض المجمعات رُفضت: `no bin array with liquidity within take range 32`
- قروض mint `4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU` رُفضت: تعذر تقييم WSOL المحافظ
- معظم مسارات WSOL فشلت `Custom 3012` على `user_token_out` لأن ATA الوسيط غير موجود
- CU الفاشلة حوالي `44566`–`44866`
- DLMM `Swap` الفاشل استهلك حوالي `7033`–`7270` CU

### المحاكاة المكتملة الوحيدة

نفس مسار تقرير 2026-12-06، لكن هذه المرة محاكاة فقط:

| الحقل | القيمة المقاسة 2026-12-20 |
| --- | --- |
| pool_a | `BnWJAjCiEjJSXwJvhFG7cFse1A3AFPuQpkqk49YDM1AA` |
| pool_b | `FKdFgMY1A2GyUschUKjDvmMEsgYmgiC51Ucw1WwgjUzG` |
| loan / mid | WSOL / `96mmVbdMphYdqCf3z37uXih7zjHQRCAV6oxJxYiYqhzh` |
| loan_amount | `8192` |
| total_repayment | `8193` |
| net_profit_raw الاقتباسي | `1826966` |
| simulation.status | `passed` |
| units_consumed | **`127485`** |
| message_version / size | v1 / `1075` بايت |
| KLend borrow CU | `37533` |
| DLMM swap 1 CU | `33579` |
| DLMM swap 2 CU | `33221` |
| KLend repay CU | `23152` |
| WSOL ATA قبل | `3663935` |
| WSOL ATA بعد المحاكاة | `5495902` |
| delta المحاكاة | `1831967` |
| transaction_submitted | `false` |

فرق `1831967 - 1826966 = 5001`. تكلفة الشبكة النموذجية في نفس السجل `cost_lamports_total=5000`. الرقمان غير متطابقين حرفيًا، لذلك لا يُغلق دفتر الربح على أنه متساوٍ.

تقرير 2026-12-06 سجّل تنفيذًا finalized لنفس المجمعين باستهلاك `127260` CU. قياس اليوم محاكاة: `127485` CU. الفرق `225` CU. هذا ليس إعادة تنفيذ.

أرباح الاقتباس الكبيرة على Devnet، مثل `71415770` أو `39876213`، بقيت غير مؤكدة لأن المحاكاة فشلت على ATA الناقص.

## 7. الأوامر

```text
cargo build -p bot --example cu_probe
cargo build -p bot --bin scan_multi
target\debug\examples\cu_probe.exe
target\debug\scan_multi.exe kamino-probe
```

بيئة التشغيل المفروضة قبل التحميل من `.env`:

```text
SOLANA_CLUSTER=devnet
ENABLE_LIVE_SUBMIT=false
SIGNER_BACKEND=disabled
APP_MODE=shadow
CUPROBE_PAYER=2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n
```

`simulateTransaction` استُخدم مع `sigVerify:false` و`replaceRecentBlockhash:true` وترميز base64، وفق مسار `simulate_v1_wire_with_accounts`. المصدر الرسمي: https://solana.com/developers/docs/rpc/http/simulatetransaction

## 8. ما لم يُعمل

- لا توقيع ولا إرسال ولا airdrop.
- لا قياس CU لسواب CLMM أو CPMM مكتمل.
- لا إنشاء ATA لأن ذلك يتطلب معاملة.
- لا جرد كامل لكل الـ 193,960 مرشحًا.
- لا مطابقة SDK خارجية للاقتباس في هذا التمرير.
- لم يُشغَّل البوت في وضع production رغم أن `.env` المحلي يضبط `APP_MODE=production`. القياس فرض `shadow`.

## 9. مخاطر مكتشفة أثناء القياس

- ملف `.env` المحلي يحتوي أسرارًا بنص واضح، منها مفاتيح خاصة ومفاتيح RPC. القيم لم تُنسخ هنا. يُوصى بتدويرها. الملف gitignored.
- `.env` يضبط `SOLANA_CLUSTER=devnet` مع `APP_MODE=production` و`SIGNER_BACKEND=env`. هذا القياس عطّل الموقّع على مستوى العملية فقط.
- `cu_probe` يرتب CLMM أولًا، لذلك حد 8 مرشحين لا يصل CPMM/DLMM بدون تصفية إضافية. أُضيفت تصفية مؤقتة للقياس ثم أُعيد الملف إلى حالته السابقة.
- أول `getProgramAccounts` لـ CPMM فشل مرة واحدة على Helius ثم نجح عند الإعادة.

## 10. الخلاصة الأولى

القياس الحي على Devnet تم للقراءة ولرسم Kamino ولمحاكاة الدورات. الدورة الوحيدة التي اكتملت داخل المحاكاة هي DLMM→DLMM على المجمعين التاريخيين باستهلاك `127485` CU. CLMM وCPMM أعطيا اقتباسًا حيًا ومحاكاة بادئة فقط. لم تُرسل أي معاملة في التمرير الأول.

## 11. متابعة ATA ثم صفقة Devnet واحدة

الشبكة: Devnet. genesis `EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG`.  
رصيد البداية لهذا التمرير: `4,997,776,050` lamports.

فُتحت ATA للـ mintات التي ظهرت في ملفات القياس فقط، وليس لكل مسارات الجرد:

| mint | ATA | الإنشاء |
| --- | --- | --- |
| `2LJSmFjYW6DwzhX8NNaSYbRvatpXxmQEA5HSrYqbJQDa` | `7fkDRwbtUp45ULCjJfoZydDNFWWSQPPkMh6DxrJbLJJN` | `2Hecj3HbLnzFhdjdv6kcPUmomkVgyqhT4CBpkVfY2Whi3kHtgJWLQkLDDPyCDL7vye28GV7WexzVMFDvEnNLP6ps` |
| `2iZf6nqh7UvxQg8qQWnm4abEemZWqcnuZBoTQunpovwk` | `GdD2278yY3b4wJagFvdonPHrRMwDEjyLSfrbLa8JvoCL` | `3EUqBdsqKrs1PiQpx5Q9M4M7SuJWw8dVNLscXqdoZviuE8aYzqEZDq5hsTVvKCmyQyzRFR827Ea9P8npwoqcA47d` |
| `2jBTJYay6WD1YVLXVvmKS9kBqp4sjG3kP42H9gmcWgMn` | `DjCHGobskjJkLuWCgoiwLcHP1YFe9d5z1NgcyNgM6Uys` | `4QQb3Hip7PSZr2tJ1idBCueq2Em5atDL6J7dFkhHMAYnLTeLZhYhKyRd6oKJKaidwppg1AgR8T7iG2k3fY59prJm` |
| `4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU` | `8wKTLzJxurG7UUR441CjAi9uCeyzx52WLjD8PFnYG9u6` | `4zaZwurmK1CcK3Ebzt4hNy75sFVv9RjgCnpDTzehiLW4eTH8YvbgQMZL9NdisJLyPXNTKjLpkbZTgRRTMCwssBYk` |
| `8wxYRiZt3mUC8deb2Mf5FEBs6UmzHGpp4KfEBpSr64qp` | `C159D5YLmAEAhBufnbGXcbsiUFKVQDL9fU6QaESoF8Jj` | `4xGgZWr1HYgBCiz8xc264i66aJBwVPKCyjWmPHWigH6fi5VQbG53ucCK68sb1UExHNUWBFwgtkoj3rJHSoRdAHzr` |
| `USDCoctVLVnvTXBEuP9s8hntucdJokbo17RwHuNXemT` | `fzrAzFwHAXuB9SBKXbfjd7Nk7PAhwBfkGQFz4CviT2R` | `2NbMvqiz3cdWm1zLwSA8FHeC6Fnse1kqM1ndbcBGmbE4tF9ofsyRJk7ycWrMjGoPpCSiZzfCniWWhbsGCGfCwpZA` |

WSOL و`96mm...` كانا موجودين مسبقًا ولم يُغلقا.

بعد فتح الحسابات:

- CLMM WSOL/USDC: 7 محاكيات ناجحة. المرشح الأول `180765` CU، delta المحاكاة `35334`. مرشح واحد فشل `TooLittleOutputReceived` / `6018`.
- CPMM: أول 8 أزواج فريدة رُفضت قبل التحجيم بسبب السبريد الحدّي. لم تُقس CU لسواب CPMM مكتمل.
- DLMM: المسار التاريخي نجح مرة أخرى بـ `127485` CU. مساران ب mint `4zMMC9...` نجحا بعد فتح ATA: `147806` و`182480` CU.

محاولة canary للبوت فشلت قبل أي إرسال: `data/discovery-inventory.json` يحتوي مجمعات Mainnet مثل USDC `EPjFWdd5...`، والترطيب نقص 79 حسابًا. لم تُرسل صفقة من البوت.

الصفقة الواحدة أُرسلت بعد محاكاة CLMM ناجحة:

- التوقيع: `3sxZDkwaj4usmtWAHB6Ekim5m1JqA6RXCRVybHXevJyAf6zkymfWpebSKrS4WczBXbGRbvsUmyCn4c3kuDxFUqXA`
- الحالة: `finalized`، `err: null`، slot `535107760`
- CU: `180765`
- الرسوم: `5000` lamports
- WSOL ATA: `3663935` → `3699269`، delta `+35334`
- USDC ATA بقي `0`
- قرض Kamino: `262144`، السداد النموذجي `262147`
- الربح الاقتباسي: `30331`
- خزنة WSOL في Kamino بقيت `12900100000`

بعد السداد أُغلقت الحسابات الستة التي فُتحت في هذا التمرير، وكلها كانت برصيد توكن `0`. الرصيد الأصلي النهائي `4,997,711,050` lamports عند slot `535107943`. حسابا WSOL و`96mm` بقيا.

هذا تنفيذ Devnet واحد لمسار CLMM. ليس إثبات ربح قابل للتكرار، وليس نتيجة Mainnet.

أداة ATA المحلية: `apps/bot/examples/devnet_ata_setup.rs`. ترفض أي genesis غير Devnet.

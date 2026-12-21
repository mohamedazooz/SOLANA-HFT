# دورة ATA على Devnet — 2026-12-21

> **تاريخ التوثيق:** 2026-12-21  
> **البيئة:** `SOLANA_CLUSTER=devnet`، RPC من `DEVNET_RPC_HTTP_URL` (مع fallback عام)  
> **الأداة:** `apps/bot/examples/devnet_ata_setup.rs` (محرك مسبق في `target\debug\examples\devnet_ata_setup.exe`)  
> **الملف:** `apps/bot/examples/devnet_ata_setup.rs`  
> **ملاحظة أمان:** لا تُحفظ المفاتيح؛ ملف المفاتيح في `secrets/solana_keypair.json` محمي عبر `.gitignore`.

## الخلاصة

تنفيذ دورة كاملة (`create` ثم `close`) على الـ devnet باستخدام أداة ATA المحلية. كل المعاملات أُرسلت وتأكدت (`transaction_submitted: true`). الحسابات الموجودة مسبقًا (WSOL و`96mm...`) لم تُمسّ.

- **mode `create`:** 6 ATA جديدة (`ata_created`) + 2 `ata_already_present`
- **mode `close`:** 6 إغلاق (`ata_closed`) + 2 `ata_close_skipped_preexisting`

## تفاصيل create (6 معاملات جديدة)

| mint | ATA | lamports | signature |
| --- | --- | ---: | --- |
| `2LJSmFjYW6DwzhX8NNaSyRvatpXxmQEA5HSrYqbJQDa` | `7fkDRwbtUp45ULCjJfoZydDNFWWSQPPkMh6DxrJbLJJN` | 754475 | `3mKxNSoAC5MPeiMjco58gHPPcFcGNaiiSGfBYv8kMMZkYuZRBNrFk8VZDDLKuXMoQk55XfnsfTunyMXiBK2SPMj` |
| `2iZf6nqh7UvxQg8qQWnm4abEemZWcqnuZBoTQunpovwk` | `GdD2278yY3b4wJagFvdonPHrRMwDEjyLSfrbLa8JvoCL` | 754475 | `449Z5Pi5f7SDVkUAUAFiRJjxMEKtVa8aL2N4L2vDK4pZ6Mz6Tg5QgFzperpNzH2WYz6E67WRTjT3N2nZsBzeo3cm` |
| `2jBTJYay6WD1YVLXVvmKS9kBqp4sjG3kP42H9gmcWgMn` | `DjCHGobskjJkLuWCgoiwLcHP1YFe9d5z1NgcyMn6Uys` | 798250 | `28h6UXU9DVe625nH6VRYMqTGD5vAsBrjBRyAQ599EnCcks5X57Je6xqrejfGAATagZErPBtHNxQBBTbMvd8Jz76p` |
| `4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU` | `8wKTLzJxurG7UUR441CjAi9uCeyzx52WLjD8PFnYG9u6` | 754475 | `jwJitqtTgzSNfTTaiB8FmfwWwW1yjLjcQDHnwfTzhM4cERG3VzYvdBG3Y6tzw8dDyL9UEc3hTYsKx419WttUifT` |
| `8wxYRiZt3mUC8deb2Mf5FEBs6UmzGWpp4KfEBpSr64qp` | `C159D5YLmAEAhBufnbGXcbsiUFKVQDL9fU6QaESoF8Jj` | 767350 | `ExAhsB9Ebeb9wB3G94szDXiYM9jHm9fVHnADcQGHYAPSpCFPndKEMkqt9cQXdjvCuDUmrXMi9iRG9zuPiQzWGN` |
| `USDCoctVLVnvTXBEuP1gM4M7SuJWw8dVNLscXqdoR9` | `fzrAzFwHAXuB9SBKXbfjdNpn3PZH4cviT2R` | 754475 | `38ESHmV91ugrTyQ35qTTneXbpFsX4aYSBGPb8VYPJfNrw8tsworAosw2uWmozJi1Pt54TnfN99xwAZxNRVvtZU9R` |

## تفاصيل close (6 إغلاق)

| mint | ATA | signature |
| --- | --- | --- |
| `2LJSmFjYW6DwzhX8NNaSyRvatpXxmQEA5HSrYqbJQDa` | `7fkDRwbtUp45ULCjJfoZydDNFWWSQPPkMh6DxrJbLJJN` | `SDprP9bY5G7rPCLd9kqYNFZb4cURUrr6aeY1JpigkkktvSbzR5xjX7keco7Wn4YbmzzhKVCz1XiX34zNEXh5f5h` |
| `2iZf6nqh7UvxQg8qQWnm4abEemZWcqnuZBoTQunpovwk` | `GdD2278yY3b4wJagFvdonPHrRMwDEjyLSfrbLa8JvoCL` | `49Us5jUesyHM8CynJzPiMcW6MaXJd5x52FKEVj7kVntFSZPiayrd3RLJ5u4Q1nNEPShnoH4jQHonGyCe3V6xmFoo` |
| `2jBTJYay6WD1YVLXVvmKS9kBqp4sjG3kP42H9gmcWgMn` | `DjCHGobskjJkLuWCgoiwLcHP1YFe9d5z1NgcyMn6Uys` | `3FQCwUGvrBRWCgJRunafXS7X4Z6mRQ6fZtgrpU499UwWeQqzdntewWVH2hXPv9S9LCWkmsRe9BRFvxjz3LryFBc` |
| `4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU` | `8wKTLzJxurG7UUR441CjAi9uCeyzx52WLjD8PFnYG9u6` | `3JpjFpbR53vn9QrQWUSbeSED3gLeXeVDUZWvRKnurMNKe77mYNFQYtxxVTX8SLWXgqURLJhzkzogkdHkZRVMhnti` |
| `8wxYRiZt3mUC8deb2Mf5FEBs6UmzGWpp4KfEBpSr64qp` | `C159D5YLmAEAhBufnbGXcbsiUFKVQDL9fU6QaESoF8Jj` | `4f9t1x3aikgx7yw3hYsE6c8vDuFCbNHAhysm3dzp3J9jPeCc3EE4jVowWLzHxc8sVPC1xgQEpsQXG4kDYYDij8rH` |
| `USDCoctVLVnvTXBEuP1gM4M7SuJWw8dVNLscXqdoR9` | `fzrAzFwHAXuB9SBKXbfjdNpn3PZH4cviT2R` | `LVw5iBGgsurTTfpwV5GvypaK2pww8J1HFmAWcqzmPs5yQXreCigTnAkX8muJKn9vsm75PAbjHhstbM6y4a9oJVx` |

## ملاحظات

- السلوك idempotent: الحسابات الموجودة مسبقًا (`96mm...` و`So111...`) لم تُمسّ في `create` أو `close`.
- الرفض على أي genesis غير Devnet (تحقق في الأداة قبل التنفيذ).
- لم تُرسل أي معاملة على شبكة أخرى.

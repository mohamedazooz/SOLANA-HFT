import re, glob
for p in glob.glob('artifacts/shadow-readiness-20261230/*.log'):
    t = open(p, encoding='utf-8', errors='replace').read()
    t2 = re.sub(r'wss?://[^\s"<>]+', '<WSURL>', t)
    t2 = re.sub(r'https?://[^\s"<>]+', '<HTTPURL>', t2)
    if t2 != t:
        open(p, 'w', encoding='utf-8').write(t2)
        print('redacted', p)
    print(p, 'api-key remnants:', t2.lower().count('api-key'), 'helius-rpc remnants:', t2.count('helius-rpc.com'))

import re
raw = open('artifacts/phase21-market-coverage-20261231/workspace-test.log','rb').read()
t = raw.decode('utf-16', errors='replace') if raw[:2] in (b'\xff\xfe', b'\xfe\xff') else raw.decode('utf-8', errors='replace')
p = sum(int(x) for x in re.findall(r'(\d+) passed', t))
f = sum(int(x) for x in re.findall(r'(\d+) failed', t))
i = sum(int(x) for x in re.findall(r'(\d+) ignored', t))
print(f'passed={p} failed={f} ignored={i} suites={t.count("test result")}')

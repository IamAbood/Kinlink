"""Lists functions the exe needs that Windows XP doesn't have.
Usage: python check_imports.py <exe> <folder with ReactOS *.spec files>
(ReactOS's lists are Windows Server 2003 level: -version=0x600+ means Vista or newer.)"""
import os, re, struct, sys

def imports(f):
    d = open(f, 'rb').read()
    pe = struct.unpack_from('<I', d, 60)[0]
    n, osz = struct.unpack_from('<H', d, pe + 6)[0], struct.unpack_from('<H', d, pe + 20)[0]
    o = pe + 24
    print('needs Windows', struct.unpack_from('<HH', d, o + 48), 'os', struct.unpack_from('<HH', d, o + 40))
    secs = [struct.unpack_from('<IIII', d, o + osz + 40 * i + 8) for i in range(n)]
    off = lambda r: next(p + r - v for s, v, z, p in secs if v <= r < v + max(s, z))
    cstr = lambda p: d[p:d.index(b'\0', p)].decode()
    p = off(struct.unpack_from('<I', d, o + 104)[0])
    while True:
        thunks, name, iat = struct.unpack_from('<I', d, p)[0], struct.unpack_from('<I', d, p + 12)[0], struct.unpack_from('<I', d, p + 16)[0]
        if not name:
            break
        t = off(thunks or iat)
        while True:
            v = struct.unpack_from('<I', d, t)[0]
            if not v:
                break
            yield cstr(off(name)).lower(), ('#%d' % (v & 0xFFFF)) if v >> 31 else cstr(off(v) + 2)
            t += 4
        p += 20
    if struct.unpack_from('<I', d, o + 96 + 13 * 8)[0]:
        print('warning: delay-loaded imports are not checked')

def xp_has(spec):
    ok = set()
    for l in open(spec, encoding='latin1'):
        l = l.split('#')[0]
        v = re.search(r'-version=(\S+)', l)
        if v and not (v[1].startswith('0x5') or '-' in v[1] and v[1].startswith('0x5')):
            continue
        m = re.match(r'\s*(@|\d+)\s+(stdcall|cdecl|fastcall|extern|varargs|stub)\s+(.*)', l)
        if m and m[2] != 'stub':
            rest = re.sub(r'(^|\s)-\S+', ' ', m[3]).split()
            ok.add(re.split(r'[(]', rest[0])[0])
            if m[1] != '@':
                ok.add('#' + m[1])
    return ok

# On the 2003 list, but Microsoft says 32-bit XP doesn't have them.
NOT_ON_XP = {'FlsAlloc', 'FlsFree', 'FlsGetValue', 'FlsSetValue', 'SetThreadStackGuarantee'}

missing = 0
have = {}
for dll, fn in imports(sys.argv[1]):
    spec = os.path.join(sys.argv[2], dll.replace('.dll', '') + '.spec')
    if dll not in have:
        have[dll] = xp_has(spec) if os.path.exists(spec) else None
    if have[dll] is None or fn not in have[dll] or fn in NOT_ON_XP:
        missing += 1
        print('MISSING' if have[dll] is not None else 'UNKNOWN DLL', dll, fn)
# Seen on a real XP PC: builds whose image passed 0x600000 crashed at start (0xc0000005), smaller ones didn't.
d = open(sys.argv[1], 'rb').read()
o = struct.unpack_from('<I', d, 60)[0] + 24
end = struct.unpack_from('<I', d, o + 28)[0] + struct.unpack_from('<I', d, o + 56)[0]
if end > 0x600000:
    missing += 1
    print('TOO BIG: ends at %#x, must stay below 0x600000' % end)
print(missing, 'missing; DLLs used:', ', '.join(have))
sys.exit(missing > 0)

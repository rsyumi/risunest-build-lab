# Makes the memory rest and forget at random places, and searches lose their patience early. None of it may change a result.
import sys
root = sys.argv[1]
def patch(path, pairs):
    text = open(path, encoding='utf8', newline='').read()
    end = '\r\n' if '\r\n' in text else '\n'
    for old, new in pairs:
        old, new = old.replace('\n', end), new.replace('\n', end)
        assert text.count(old) == 1, (old, text.count(old))
        text = text.replace(old, new)
    open(path, 'w', encoding='utf8', newline='').write(text)
patch(root + '/crates/regress/src/memo.rs', [
    ('pub(crate) fn rests(&self, now: u64) -> bool { now < self.rest }',
     '''pub(crate) fn rests(&self, now: u64) -> bool {
        let of = |seed: u64| { let z = (seed ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(0xbf58_476d_1ce4_e5b9); (z ^ (z >> 29)).wrapping_mul(0x94d0_49bb_1331_11eb) >> 40 };
        // Phases of another length, and in some of them single steps.
        let phase = 1 + of(now / 512) % 40;
        of(now / phase + (phase << 40)) % 5 < 1 + of(now / 4096 + 7) % 4
    }'''),
    ('        self.cost += cost;\n        self.cost <= self.granted || self.settle(now)',
     '        self.cost += cost;\n        if now.wrapping_mul(0xd134_2543_de82_ef95) >> 57 == 0 { self.forget(); (self.room.0)(self.held); }\n        true'),
])
patch(root + '/crates/core/regex/src/engine.rs', [('const EXTRA_UNITS: u64 = 1024;', 'const EXTRA_UNITS: u64 = 1;')])

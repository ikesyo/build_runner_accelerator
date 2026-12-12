"""Read pinned native graph evidence for the published compiler regression."""
from pathlib import Path


class Reader:
    def __init__(self, path):
        self.data = Path(path).read_bytes()
        assert self.data[:5] == b'BRAG\x05', self.data[:5]
        self.header_schema = int.from_bytes(self.data[5:9], 'big')
        assert int.from_bytes(self.data[9:13], 'big') == len(self.data) - 13
        self.offset = 13

    def take(self, n):
        end = self.offset + n
        assert end <= len(self.data)
        value = self.data[self.offset:end]
        self.offset = end
        return value

    def varint(self):
        value = 0
        shift = 0
        while True:
            byte = self.take(1)[0]
            value |= (byte & 0x7F) << shift
            if (byte & 0x80) == 0:
                return value
            shift += 7

    def boolean(self):
        byte = self.take(1)
        assert byte in (b'\x00', b'\x01')
        return byte == b'\x01'

    def string(self):
        return self.take(self.varint()).decode()

    def strings(self):
        return [self.string() for _ in range(self.varint())]

    def mapping(self, value):
        result = {}
        for _ in range(self.varint()):
            key = self.string()
            result[key] = value()
        return result


def native_graph(root):
    r = Reader(root / '.dart_tool/build_runner_accelerator/graph-v3.bin')
    assert r.header_schema == 11, 'update the pinned native graph reader'
    assert r.varint() == 11, 'update the pinned native graph reader'
    r.string()
    r.boolean()
    for _ in range(r.varint()):
        r.string(); r.boolean(); r.string(); r.varint()
        if r.boolean():  # Optional physical file stamp.
            for _ in range(8):
                r.varint()
    actions = {}
    for _ in range(r.varint()):
        key = r.string()
        if r.boolean():
            r.string(); r.string(); r.string()
        builder, primary = r.string(), r.string()
        reads, resolver_reads = r.strings(), r.strings()
        content_reads, entrypoints = r.strings(), r.strings()
        globs = [(r.string(), r.string()) for _ in range(r.varint())]
        outputs = r.strings()
        r.mapping(r.string)
        status = r.string()
        actions[key] = dict(builder=builder, input=primary, reads=reads,
                            resolver_reads=resolver_reads,
                            content_reads=content_reads, entrypoints=entrypoints,
                            globs=globs, outputs=outputs, status=status)
    r.mapping(r.strings)
    # API fingerprint records carry a digest and a fingerprint.
    r.mapping(lambda: (r.string(), r.string()))
    r.mapping(r.boolean)
    inputs = r.mapping(r.strings)
    globs = r.mapping(lambda: r.mapping(r.strings))
    r.strings()
    r.boolean()
    assert r.offset == len(r.data)
    return actions, inputs, globs

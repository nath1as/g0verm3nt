"""A tiny CSV line splitter."""


def split_csv(line):
    """Split one CSV line. Fields may be double-quoted; inside quotes a doubled quote ("")
    stands for one literal quote and commas do not split."""
    fields = []
    cur = []
    quoted = False
    i = 0
    while i < len(line):
        ch = line[i]
        if quoted:
            if ch == '"':
                if i + 1 < len(line) and line[i + 1] == '"':
                    cur.append('"')
                    i += 1
                else:
                    quoted = False
            else:
                cur.append(ch)
        else:
            if ch == '"':
                quoted = True
            elif ch == ",":
                fields.append("".join(cur))
                cur = []
            else:
                cur.append(ch)
        i += 1
    fields.append("".join(cur))
    return fields


def join_csv(fields):
    """Inverse of split_csv: quote a field when it holds a comma or a quote."""
    out = []
    for f in fields:
        if "," in f or '"' in f:
            f = '"' + f.replace('"', '""') + '"'
        out.append(f)
    return ",".join(out)

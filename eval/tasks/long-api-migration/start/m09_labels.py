import legacy


def short_label(cfg, text):
    return legacy.pad_name(cfg, text, 6)


def labels(cfg, texts):
    return [legacy.pad_name(cfg, t, 9) for t in legacy.clip_list(cfg, texts)]


def label_with_tags(cfg, text):
    return legacy.pad_name(cfg, text, 12) + "[" + legacy.join_tags(cfg, []) + "]"

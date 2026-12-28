"""Prints the offsets of time zones, for hours that are given as `<zone> <first hour since 1970> <last one> <step>`.

For each line, that's two lists for times in UTC and for local times. They only have the positions where the offset changes, each with the new one in seconds.
"""

import sys
from datetime import datetime, timedelta, timezone
from zoneinfo import ZoneInfo

EPOCH = datetime(1970, 1, 1)


def seconds(offset):
    return offset.days * 86400 + offset.seconds


for line in sys.stdin:
    name, first, last, step = line.split()
    zone = ZoneInfo(name)
    for is_local in [False, True]:
        before, changes = None, []
        for position, hour in enumerate(range(int(first), int(last), int(step))):
            time = EPOCH + timedelta(hours=hour)
            if is_local:
                # If the time is skipped, the first one is the offset before that, and if it's there twice, the second one is the offset after that. Both are the smaller one.
                offset = min(zone.utcoffset(time.replace(fold=fold)) for fold in [0, 1])
            else:
                offset = time.replace(tzinfo=timezone.utc).astimezone(zone).utcoffset()
            offset = seconds(offset)
            if offset != before:
                changes.append(f"{position}:{offset}")
                before = offset
        print(" ".join(changes))

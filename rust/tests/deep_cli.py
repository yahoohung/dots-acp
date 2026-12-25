#!/usr/bin/env python3
"""Isolated PTY peer for the submit, recovery and watchdog regressions."""
import os
import re
import select
import time
import tty

tty.setraw(0)
mode = open('mode').read()

def show(s):
    os.write(1, b'\x1b[2J\x1b[H' + s.encode())

def mark(name):
    open(name, 'w').close()

def read(end):
    b = b''
    while not b.endswith(end):
        if not select.select([0], [], [], 8)[0]:
            raise SystemExit(0)
        v = os.read(0, 1)
        if not v:
            raise SystemExit(0)
        b += v
    return b

def paste():
    b = read(b'\x1b[201~')
    assert b.startswith(b'\x1b[200~')
    return b[6:-6].decode()

header = 'model: fixture\r\ndirectory: .\r\n'
rule = '────────\r\n'
show(header + rule + '› Ask Codex to do anything\r\n' + rule + '? for shortcuts')
assert read(b'/dot') == b'/dot'
show(header + '› /dot  open your Dot conversation\r\n' + rule + '› /dot\r\n' + rule)
assert read(b'\r') == b'\r'
foot = 'Dot · idle · ⌃/ to switch · ⌃c to close'
show(('› unsubmitted previous draft\r\n' if mode == 'restored' else '? for shortcuts · ') + foot)

if mode == 'lost_auto' and os.path.exists('entered'):
    mark('attempted_readback')
    raise SystemExit
if mode == 'recover_previous':
    head, tail, sid = open('original').read().split()
    mark('read_only_recover')
    show('\r\n'.join([head, 'DOTS-SESSION ' + sid, 'DOTS-PART 1 FINAL', 'found-first', tail, '? for shortcuts · ' + foot]))
    time.sleep(1.2)
    raise SystemExit
if mode == 'recover_size':
    head, tail, sid, sz = open('meta').read().split()
    show('\r\n'.join([head, 'DOTS-SESSION ' + sid, 'DOTS-PART 2 FINAL', 'b' * int(sz), tail, '? for shortcuts · ' + foot]))
    time.sleep(1.7)
    raise SystemExit

chip = ''
if mode.startswith('chip'):
    assert paste().endswith('0.png')
    chip = '[Image #1]\r\n'
    show(chip + foot)
draft = paste()
if mode in ('folded', 'multiline'):
    show(('[Pasted Content %d chars]' % len(draft) if mode == 'folded' else draft.replace('\n', '\r\n')) + '\r\n' + foot)
    draft = paste()
head = re.search('\\n(R[0-9a-f]{8})\\n', draft)[1]
tail = re.search('\\n(END[0-9a-f]{6})\\n', draft)[1]
sid = re.search('\\nDOTS-SESSION ([0-9a-f]{32})\\n', draft)[1]
if mode == 'missing_body':
    draft = draft.replace('sample owner', '')
if mode == 'wrong_scope':
    draft = draft.replace(sid, 'b' * 32)
if mode == 'restored':
    draft = 'unsubmitted previous draft' + draft

if mode == 'lost_auto':
    import sqlite3
    record = sqlite3.connect('private/composer-sends.sqlite')
    # Release this writer only once the synthetic terminal has received Enter.
    record.execute('BEGIN IMMEDIATE')
    if os.path.exists('inject'):
        record.execute("CREATE TRIGGER fail_insert BEFORE INSERT ON dispatched BEGIN SELECT RAISE(ABORT, 'synthetic dispatch error'); END;")
    open('original', 'w').write(f'{head} {tail} {sid}')

if mode.startswith('db_'):
    import sqlite3
    con = sqlite3.connect('t3.sqlite')
    # Delay the final owner lookup until the redraw has been queued.
    con.execute('BEGIN EXCLUSIVE')
if mode in ('bordered', 'changed_editor', 'empty_footer', 'unexpected_label'):
    extra = {'changed_editor': '› new draft\r\n', 'unexpected_label': 'other\r\n'}.get(mode, '')
    status = ('? for shortcuts · ' if mode == 'empty_footer' else '') + foot
    show(rule + '› ' + draft.replace('\n', '\r\n  ') + '\r\n' + rule + extra + status)
else:
    prefix = '\r\n' if mode == 'edge_newline' else ''
    show(prefix + chip + draft.replace('\n', '\r\n') + '\r\n' + foot)

if mode.startswith('db_'):
    time.sleep(0.34)
    if mode == 'db_revoked':
        con.execute("UPDATE orchestration_v2_projection_runs SET status='cancelled'")
    elif mode == 'db_draft':
        show('› replacement draft\r\n' + foot)
    elif mode == 'db_working':
        show(draft.replace('\n', '\r\n') + '\r\n' + foot.replace('idle', 'working'))
    elif mode == 'db_rejected':
        show('Error: HTTP 403 Forbidden')
    elif mode == 'db_lost_session':
        show(draft.replace(sid, 'b' * 32).replace('\n', '\r\n') + '\r\n' + foot)
    mark('changed')
    con.commit()
    con.close()

if mode == 'chip_no_frame':
    time.sleep(0.34)
    show(chip + 'unrelated text\r\n' + foot)
if mode in ('redraw', 'chip', 'cancel', 'denied', 'owner', 'unchanged'):
    while not os.path.exists('recheck'):
        time.sleep(0.01)
    if mode == 'unchanged':
        show(draft.replace('\n', '\r\n') + '\r\n' + foot)
    if mode == 'redraw':
        show('› replacement draft\r\n' + foot)
    if mode == 'chip':
        show(draft.replace('\n', '\r\n') + '\r\n' + foot)
    if mode == 'denied':
        show('Error: HTTP 403 Forbidden')
    mark('changed')
if read(b'\r') != b'\r':
    raise SystemExit(1)

mark('entered')

if mode == 'lost_auto':
    record.commit()
    record.close()
    time.sleep(0.1)
    raise SystemExit
if mode == 'journal_failure':
    time.sleep(1)
    raise SystemExit
if mode == 'working_slow':
    show(foot.replace('idle', 'working'))
    time.sleep(1.75)
if mode == 'stationary':
    show('Connecting a')
    time.sleep(5)
    raise SystemExit
if mode == 'toggle':
    for i in range(50):
        show(foot if i % 2 == 0 else 'Connecting...')
        time.sleep(0.32)
    raise SystemExit
if mode == 'spinner':
    for i in range(175):
        show('Connecting ' + ['a', 'b'][i % 2])
        time.sleep(0.25)
    raise SystemExit
if mode == 'wrong_reply':
    sid = 'b' * 32

def frame(text):
    return '\r\n'.join([head, 'DOTS-SESSION ' + sid, 'DOTS-PART 1 FINAL', text, tail])
show(frame('ok') + ('\r\n' + frame('ok' if mode == 'duplicate' else 'different') if mode in ('duplicate', 'conflict') else '') + '\r\n' + foot)
time.sleep(4)

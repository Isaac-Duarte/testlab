#!/usr/bin/env python3
"""Builds the Testlab prototype artboards (Design canvas .dc.html files) from
screens/*.html + the shared app shell, and writes project/canvas.json.

Usage:  python3 gen.py [--out DIR] [Board.dc.html ...]
Output defaults to ./project (git-ignored build output). The stylesheet
assets/testlab.css is uploaded to the canvas as an asset; CSS below is its URL.
"""
import json, re, sys, os

ROOT = os.path.dirname(os.path.abspath(__file__))
SRC = os.path.join(ROOT, 'screens')
OUT = os.path.join(ROOT, 'project')
CSS = '/_blob/4b2a7db9124d2128875b5ab8a59a6744'
FONTS = '<link rel="preconnect" href="https://fonts.googleapis.com">\n<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Inter:wght@400..700&amp;family=Instrument+Sans:wdth,wght@75..100,400..700&amp;family=JetBrains+Mono:wght@400..600&amp;display=swap">'

I = {
 'machines': '<rect x="3" y="4" width="18" height="13" rx="2"></rect><path d="M8 21h8M12 17v4"></path>',
 'images': '<circle cx="12" cy="12" r="9"></circle><circle cx="12" cy="12" r="2.5"></circle><path d="M16.5 7.5a6.5 6.5 0 0 1 1.6 3"></path>',
 'help': '<circle cx="12" cy="12" r="9"></circle><path d="M9.5 9.5a2.5 2.5 0 1 1 3.5 2.3c-.6.3-1 .9-1 1.6v.4M12 17h.01"></path>',
 'agents': '<rect x="4" y="4" width="16" height="16" rx="3"></rect><circle cx="12" cy="10" r="2.5"></circle><path d="M8 16.5c.8-1.6 2.3-2.5 4-2.5s3.2.9 4 2.5"></path>',
 'team': '<circle cx="9" cy="8" r="3"></circle><path d="M3.5 19c.8-3 3-4.5 5.5-4.5s4.7 1.5 5.5 4.5"></path><path d="M15.5 5.2a3 3 0 0 1 0 5.6M17.5 14.8c1.5.6 2.5 2 3 4.2"></path>',
 'setup': '<path d="M10 6h10M10 12h10M10 18h10"></path><path d="M3.5 6l1.4 1.4L7.5 5M3.5 12l1.4 1.4L7.5 11M3.5 18l1.4 1.4L7.5 17"></path>',
}

def icon(k, size=18):
    return f'<svg width="{size}" height="{size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">{I[k]}</svg>'

LOGO = ('<svg width="22" height="22" viewBox="0 0 32 32" aria-hidden="true" style="flex:none;display:block"><rect x="3" y="3.5" width="26" height="22" rx="6" fill="none" stroke="var(--foreground)" stroke-width="2.5"></rect>'
        '<path d="M4.25 16.6C8.1 14.6 12 14.6 16 16.6S23.9 18.6 27.75 16.6V19.5A4.75 4.75 0 0 1 23 24.25H9A4.75 4.75 0 0 1 4.25 19.5Z" fill="var(--primary)"></path>'
        '<circle cx="20.5" cy="20.4" r="1.4" fill="var(--card)"></circle><circle cx="11" cy="21" r="0.9" fill="var(--card)"></circle>'
        '<path d="M11.5 29.25H20.5" stroke="var(--foreground)" stroke-width="2.5" stroke-linecap="round"></path></svg>'
        '<span style="font-family:var(--font-display);font-weight:650;font-stretch:90%;font-size:23px;line-height:1;letter-spacing:-0.035em">testlab</span>')

USERS = {
 'dana': ('DK', 'Dana Kim', 'Admin, signed in with Tailscale', True),
 'alex': ('AC', 'Alex Chen', 'Member, signed in with Tailscale', False),
 # 'dyn': name/role come from the screen's renderVals (userIni, userName, userSub, isAdmin)
 'dyn': ('{{ userIni }}', '{{ userName }}', '{{ userSub }}', None),
}

def navlink(href, k, label, active, extra=''):
    cur = ' aria-current="page"' if active == k else ''
    return f'<a href="{href}"{cur}>{icon(k)}<span>{label}</span>{extra}</a>'

def job_html(label, pct):
    return (f'<div style="display:flex;flex-direction:column;gap:5px"><div class="xs" style="display:flex;justify-content:space-between;gap:8px">'
            f'<span style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap">{label}</span><span class="muted num">{pct}</span></div>'
            f'<div class="prog" style="height:4px"><span style="width:{pct}"></span></div></div>')

def sidebar(active, user, jobs, mcount, dyn_job=None):
    """jobs: list of (label, pct-string). dyn_job: (label, pct, cond, countText) holes for a job shown only when cond is true."""
    ini, name, sub, admin = USERS[user]
    cnt = f'<span class="count" style="margin-left:auto">{mcount}</span>' if mcount else ''
    s = ['<aside class="side" aria-label="Testlab navigation">',
         f'<a href="Main.dc.html" aria-label="testlab home: Machines" style="display:flex;align-items:center;gap:8px;padding:2px 10px 14px;text-decoration:none;color:var(--foreground)">{LOGO}</a>',
         '<nav class="nav" aria-label="Main">',
         navlink('Main.dc.html', 'machines', 'Machines', active, cnt),
         navlink('Images.dc.html', 'images', 'Images', active),
         navlink('Help.dc.html', 'help', 'Help', active),
         '</nav>']
    adm = ['<div class="nav-label">Admin</div>', '<nav class="nav" aria-label="Admin">',
           navlink('AgentProfiles.dc.html', 'agents', 'Agent profiles', active),
           navlink('Team.dc.html', 'team', 'Team and capacity', active),
           navlink('Setup.dc.html', 'setup', 'Host setup', active), '</nav>']
    if admin is None:
        s += ['<sc-if value="{{ isAdmin }}" hint-placeholder-val="{{ true }}">'] + adm + ['</sc-if>']
    elif admin:
        s += adm
    # Jobs + user stay in view while the page scrolls (sticky to the bottom of the sidebar).
    s.append('<div class="hide-sm side-foot">')
    if jobs or dyn_job:
        count = dyn_job[3] if dyn_job else f'{len(jobs)} running'
        s.append('<div style="border:1px solid var(--border);border-radius:10px;padding:12px;display:flex;flex-direction:column;gap:10px;background:var(--sidebar)">')
        s.append(f'<div style="display:flex;justify-content:space-between;align-items:center"><span class="xs" style="font-weight:600">Jobs on the server</span><span class="xs muted">{count}</span></div>')
        if dyn_job:
            s.append(f'<sc-if value="{dyn_job[2]}" hint-placeholder-val="{{{{ false }}}}">{job_html(dyn_job[0], dyn_job[1])}</sc-if>')
        for label, pct in jobs:
            s.append(job_html(label, pct if isinstance(pct, str) else f'{pct}%'))
        s.append('</div>')
    s.append(f'<div style="display:flex;gap:10px;align-items:center;padding:4px 6px"><span aria-hidden="true" style="width:32px;height:32px;border-radius:9999px;background:var(--accent);color:var(--accent-foreground);display:grid;place-items:center;font-size:12px;font-weight:700;flex:none">{ini}</span><span style="display:flex;flex-direction:column;line-height:1.35"><span style="font-weight:600;font-size:13px">{name}</span><span class="xs muted">{sub}</span></span></div>')
    s.append('</div></aside>')
    return '\n'.join(s)

def build(out, src, title, w, h, active=None, user='dana', jobs=None, mcount=7, shell=True, subs=None, dyn_job=None, **_):
    text = open(os.path.join(SRC, src)).read()
    # Substitute first, so PROPS defaults and the script both get the real values.
    for k, v in (subs or {}).items():
        text = text.replace(k, v)
    body, script = text.split('<!--SCRIPT-->')
    props_m = re.search(r'<!--PROPS(.*?)-->', script, re.S)
    props = json.loads(props_m.group(1)) if props_m else {}
    script = re.sub(r'<!--PROPS.*?-->', '', script, flags=re.S).strip()
    assert '@@' not in body + script + json.dumps(props), f'unsubstituted placeholder in {out}'
    allprops = {"theme": {"editor": "enum", "options": ["dark", "light"], "default": "dark", "section": "Display"}}
    allprops.update(props)
    allprops["$preview"] = {"width": w, "height": h}
    pj = json.dumps(allprops, ensure_ascii=False).replace('&', '&amp;').replace("'", '&#39;')
    if shell:
        inner = f'<div class="tl {{{{ themeClass }}}} app" style="position:relative">\n{sidebar(active, user, jobs, mcount, dyn_job)}\n<main class="main">\n{body.strip()}\n</main>\n</div>'
    else:
        inner = body.strip()
    html = f'''<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Testlab: {title}</title>
<script src="./support.js"></script>
<link rel="stylesheet" href="{CSS}">
</head>
<body>
<x-dc>
<helmet>
{FONTS}
<style>
body{{margin:0}}
</style>
</helmet>
{inner}
</x-dc>
<script type="text/x-dc" data-dc-script data-props='{pj}'>
class Component extends DCLogic {{
tc() {{ return (this.props.theme ?? 'dark') === 'light' ? 'light' : 'dark'; }}
{script}
}}
</script>
</body>
</html>
'''
    os.makedirs(OUT, exist_ok=True)
    open(os.path.join(OUT, out), 'w').write(html)
    print(out, len(html))

JOBS = [('Creating ubuntu-desk-sam', 62), ('Downloading Fedora 45', 46)]
D = dict(active='machines', jobs=JOBS, mcount=4)
# x, y = position on the canvas; row A is the main path, row B the rest.
SCREENS = {
 'Main.dc.html': dict(src='machines.html', title='Machines', label='Machines (home)', w=1440, h=1260, x=0, y=0, **D, subs={'@@VARIANT@@': 'team'}),
 'NewMachine.dc.html': dict(src='wizard.html', title='New machine', label='New machine wizard', w=1440, h=1300, x=1520, y=0, active='machines', user='dyn', jobs=JOBS, mcount=4,
                            dyn_job=('{{ jobLabel }}', '{{ jobPct }}', '{{ s5 }}', '{{ jobCount }}')),
 'MachinesCreating.dc.html': dict(src='machines.html', title='Machines, new machine creating', label='Machines: new machine creating', w=1440, h=1200, x=3040, y=0, active='machines',
                                  jobs=[('Creating win11-dana-2', '{{ newPctStr }}')] + JOBS, mcount=5, subs={'@@VARIANT@@': 'created'}),
 'MachineCreating.dc.html': dict(src='detail.html', title='win11-dana-2 (creating)', label='Machine detail: creating', w=1440, h=1000, x=4560, y=0, **D, subs={'@@MID@@': 'creating'}),
 'Machine.dc.html': dict(src='detail.html', title='win11-controlup', label='Machine detail', w=1440, h=1100, x=6080, y=0, **D, subs={'@@MID@@': 'controlup'}),
 'Console.dc.html': dict(src='console.html', title='Desktop of win11-controlup', label='Console: Windows desktop', w=1440, h=900, x=7600, y=0, shell=False, subs={'@@KIND@@': 'desktop'}),
 'MachineUbuntu.dc.html': dict(src='detail.html', title='ubuntu-srv-01', label='Machine detail: Linux server', w=1440, h=1100, x=9120, y=0, **D, subs={'@@MID@@': 'ubuntu'}),
 'ConsoleTerminal.dc.html': dict(src='console.html', title='Terminal of ubuntu-srv-01', label='Console: Linux terminal', w=1440, h=900, x=10640, y=0, shell=False, subs={'@@KIND@@': 'terminal'}),
 'Setup.dc.html': dict(src='setup.html', title='First-run setup', label='First-run setup (admin)', w=1440, h=1280, x=0, y=1720, shell=False),
 'MachinesEmpty.dc.html': dict(src='machines.html', title='Machines, first day', label='Machines: first day, empty', w=1440, h=1000, x=1520, y=1720, active='machines', user='alex', jobs=JOBS, mcount=0, subs={'@@VARIANT@@': 'empty'}),
 'Images.dc.html': dict(src='images.html', title='Images', label='Image library', w=1440, h=1120, x=3040, y=1720, **{**D, 'active': 'images'}),
 'AgentProfiles.dc.html': dict(src='agents.html', title='Agent profiles', label='Agent profiles (admin)', w=1440, h=1340, x=4560, y=1720, **{**D, 'active': 'agents'}),
 'Team.dc.html': dict(src='team.html', title='Team and capacity', label='Team and capacity (admin)', w=1440, h=1680, x=6080, y=1720, **{**D, 'active': 'team'}),
 'Help.dc.html': dict(src='help.html', title='Help', label='Help', w=1440, h=1760, x=7600, y=1720, **{**D, 'active': 'help'}),
}

def write_canvas():
    """project/canvas.json from canvas.src.json (keeps editor keys) + SCREENS frames."""
    c = json.load(open(os.path.join(ROOT, 'canvas.src.json')))
    have = [n for n in SCREENS if os.path.exists(os.path.join(OUT, n))]
    c['boards'] = {n: {"expand": "fill", "h": SCREENS[n]['h'], "is_interactive": True, "title": SCREENS[n]['label'], "w": SCREENS[n]['w'], "x": SCREENS[n]['x'], "y": SCREENS[n]['y']} for n in have}
    c['order'] = have
    json.dump(c, open(os.path.join(OUT, 'canvas.json'), 'w'), ensure_ascii=False, indent=2)

if __name__ == '__main__':
    args = sys.argv[1:]
    if '--out' in args:
        i = args.index('--out'); OUT = os.path.abspath(args[i + 1]); del args[i:i + 2]
    for n in (args or list(SCREENS)):
        build(n, **SCREENS[n])
    write_canvas()

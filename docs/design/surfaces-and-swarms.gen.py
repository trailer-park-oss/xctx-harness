import json, random, sys
random.seed(7)
E=[]
def _id(): return "e%08x"%random.getrandbits(32)
def base(t,x,y,w,h,**k):
    d=dict(id=_id(),type=t,x=x,y=y,width=w,height=h,angle=0,strokeColor=k.get("stroke","#1e1e1e"),
      backgroundColor=k.get("bg","transparent"),fillStyle=k.get("fill","solid"),strokeWidth=k.get("sw",2),
      strokeStyle=k.get("ss","solid"),roughness=k.get("rough",1),opacity=k.get("op",100),groupIds=k.get("g",[]),
      frameId=k.get("frame"),roundness=k.get("round",{"type":3}),seed=random.randint(1,2**31),version=1,
      versionNonce=random.randint(1,2**31),isDeleted=False,boundElements=[],updated=1,link=None,locked=False)
    return d
def rect(x,y,w,h,**k):
    d=base("rectangle",x,y,w,h,**k); E.append(d); return d
def ell(x,y,w,h,**k):
    d=base("ellipse",x,y,w,h,round={"type":2},**k); E.append(d); return d
def text(x,y,s,size=20,color="#1e1e1e",font=5,align="left",frame=None,g=None,w=None):
    lines=s.split("\n"); cw=size*0.6 if font!=3 else size*0.62
    def lw(l): return sum(cw*(1.25 if ch.isupper() else 1.0) for ch in l)
    width=w or max(lw(l) for l in lines)+8; height=len(lines)*size*1.25
    d=base("text",x,y,width,height,stroke=color,round=None,frame=frame,g=g or [])
    d.update(text=s,originalText=s,fontSize=size,fontFamily=font,textAlign=align,verticalAlign="top",
             containerId=None,autoResize=True,lineHeight=1.25)
    if align=="center": d["x"]=x-width/2
    E.append(d); return d
def arrow(x1,y1,x2,y2,label=None,color="#495057",ss="solid",frame=None,bend=0,size=16):
    pts=[[0,0],[ (x2-x1)/2, (y2-y1)/2+bend ],[x2-x1,y2-y1]] if bend else [[0,0],[x2-x1,y2-y1]]
    d=base("arrow",x1,y1,abs(x2-x1),abs(y2-y1),stroke=color,ss=ss,round={"type":2},frame=frame)
    d.update(points=pts,lastCommittedPoint=None,startBinding=None,endBinding=None,startArrowhead=None,
             endArrowhead="arrow",elbowed=False)
    E.append(d)
    if label: text((x1+x2)/2,(y1+y2)/2+bend/2-size-6,label,size=size,color=color,align="center",frame=frame)
    return d
def frame(x,y,w,h,name):
    d=base("frame",x,y,w,h,round=None,sw=2,rough=0); d["name"]=name; E.append(d); return d["id"]

C=dict(blue="#1971c2",lblue="#e7f5ff",green="#2f9e44",lgreen="#ebfbee",orange="#f08c00",lorange="#fff4e6",
       red="#e03131",lred="#fff5f5",violet="#7048e8",lviolet="#f3f0ff",grey="#868e96",lgrey="#f8f9fa",dark="#1e1e1e",
       teal="#0c8599",lteal="#e3fafc",yellow="#fff9db")

# ---------- surface card helper: header / body / footer ----------
def surface(x,y,w,h,kind,title,body_lines,footer,color,lcolor,fr,status=None,icon="◆",bodysize=16):
    g=[_id()]
    rect(x,y,w,h,stroke=color,bg="#ffffff",frame=fr,g=g)
    rect(x,y,w,36,stroke=color,bg=lcolor,frame=fr,g=g)
    text(x+12,y+7,f"{icon}  {title}",size=18,color=color,frame=fr,g=g)
    text(x+w-62,y+8,"⤢  ✕",size=16,color=C["grey"],frame=fr,g=g)
    if status: 
        ell(x+w-80,y+13,10,10,stroke=status,bg=status,frame=fr,g=g)
    text(x+12,y+46,"\n".join(body_lines),size=bodysize,color=C["dark"],frame=fr,g=g,font=5)
    if footer:
        rect(x+8,y+h-38,w-16,30,stroke=C["grey"],bg=C["lgrey"],frame=fr,g=g,sw=1)
        text(x+16,y+h-33,footer,size=15,color=C["grey"],frame=fr,g=g)
    text(x,y-24,kind,size=15,color=C["grey"],frame=fr,g=g)
    return g

# =============== FRAME A: ONE SURFACE =================
AX,AY,AW,AH=0,0,1900,1250
fa=frame(AX,AY,AW,AH,"A · One Surface — widget, harness and browser are the same thing")
text(AX+40,AY+30,"One Surface, many shapes",size=44,color=C["dark"],frame=fa)
text(AX+40,AY+90,"Every thing on screen is a Surface: a header (icon · title · live status · actions), a body (any content),\nand a footer (the input that fits the content). Kind and size are just two dials you can turn — by mouse, keyboard, or the agent.",size=20,color=C["grey"],frame=fa)

# anatomy
ax,ay=AX+60,AY+190
rect(ax,ay,520,330,stroke=C["violet"],bg="#ffffff",frame=fa,sw=3)
rect(ax,ay,520,50,stroke=C["violet"],bg=C["lviolet"],frame=fa)
text(ax+16,ay+12,"◆ icon   title          ● status   ⤢ ⇱ ✕",size=20,color=C["violet"],frame=fa)
rect(ax+16,ay+66,488,190,stroke=C["violet"],bg=C["lgrey"],ss="dashed",frame=fa,sw=1)
text(ax+256,ay+120,"BODY slot\ntranscript · web page · checklist ·\ndiff · chart · image · agent grid",size=20,color=C["violet"],align="center",frame=fa)
rect(ax+16,ay+272,488,42,stroke=C["violet"],bg=C["lviolet"],frame=fa,sw=1)
text(ax+30,ay+282,"FOOTER: composer / address bar / “+ add item”",size=18,color=C["violet"],frame=fa)
text(ax,ay+345,"Anatomy (identical for all kinds)",size=18,color=C["grey"],frame=fa)

# size dial
sx,sy=AX+680,AY+190
text(sx,sy,"SIZE dial",size=26,color=C["blue"],frame=fa)
# chip
rect(sx,sy+50,170,34,stroke=C["blue"],bg=C["lblue"],frame=fa,round={"type":3})
text(sx+12,sy+57,"✦ fix-ci  ◐ 3/5",size=17,color=C["blue"],frame=fa)
text(sx,sy+90,"CHIP · lives in the tab bar\nor breadcrumb, glanceable",size=15,color=C["grey"],frame=fa)
# card
rect(sx+250,sy+40,230,150,stroke=C["blue"],bg="#ffffff",frame=fa)
rect(sx+250,sy+40,230,30,stroke=C["blue"],bg=C["lblue"],frame=fa)
text(sx+260,sy+45,"✦ fix-ci          ◐",size=16,color=C["blue"],frame=fa)
text(sx+260,sy+80,"☑ read logs\n◐ patch flaky test\n☐ open PR",size=16,frame=fa)
text(sx+250,sy+196,"CARD · pinned top-right,\nfloating over a pane",size=15,color=C["grey"],frame=fa)
# pane
rect(sx+560,sy+20,300,250,stroke=C["blue"],bg="#ffffff",frame=fa)
rect(sx+560,sy+20,300,30,stroke=C["blue"],bg=C["lblue"],frame=fa)
text(sx+570,sy+25,"✦ fix-ci · harness        ◐",size=16,color=C["blue"],frame=fa)
text(sx+572,sy+60,"▍ make CI green\n● Bash  cargo test\n  └ 2 failed\n● Edit  tests/net.rs +4 -1\nThe flake is a timeout…",size=15,frame=fa,font=3)
rect(sx+568,sy+232,284,30,stroke=C["grey"],bg=C["lgrey"],frame=fa,sw=1)
text(sx+576,sy+237,"Message…           Effort ▾  ↑",size=14,color=C["grey"],frame=fa)
text(sx+560,sy+276,"PANE · a split in the layout",size=15,color=C["grey"],frame=fa)
# window
rect(sx+920,sy+60,200,170,stroke=C["blue"],bg="#ffffff",frame=fa,ss="dashed")
text(sx+932,sy+68,"● ● ●   fix-ci",size=15,color=C["blue"],frame=fa)
text(sx+932,sy+110,"its own window,\non another\ndisplay / Space",size=16,color=C["grey"],frame=fa)
text(sx+920,sy+236,"WINDOW · torn off",size=15,color=C["grey"],frame=fa)
arrow(sx+172,sy+66,sx+246,sy+90,"click",C["blue"])
arrow(sx+484,sy+110,sx+556,sy+110,None,C["blue"])
text(sx+478,sy+78,"⤢ drag out",size=15,color=C["blue"],frame=fa)
arrow(sx+864,sy+150,sx+916,sy+150,None,C["blue"])
text(sx+866,sy+160,"tear off",size=15,color=C["blue"],frame=fa)
arrow(sx+556,sy+250,sx+300,sy+300,"⇱ pin / ⌘. collapse",C["blue"],bend=70)
arrow(sx+246,sy+170,sx+90,sy+130,"minimize",C["blue"],bend=40)

# kind dial
kx,ky=AX+60,AY+640
text(kx,ky,"KIND dial — the same surface becomes something else, keeping its identity, history and place",size=26,color=C["orange"],frame=fa)
surface(kx,ky+80,380,260,"WIDGET","Release checklist",["☑ bump version","◐ write changelog","☐ tag v0.4","☐ announce"],"+ add item",C["green"],C["lgreen"],fa,status=C["orange"],icon="☑")
surface(kx+600,ky+80,420,260,"HARNESS","Release checklist · agent",["▍ do the checklist","● Edit  CHANGELOG.md  +18","◐ tag v0.4 …","(items tick themselves as it works)"],"Steer this turn…",C["violet"],C["lviolet"],fa,status=C["violet"],icon="✦")
surface(kx+1240,ky+80,420,260,"BROWSER","Release checklist · github.com",["┌ Releases · v0.4 draft ─────┐","│  ✔ CI green   ✔ notes      │","│  [ Publish release ]       │","└────────────────────────────┘"],"github.com/org/repo/releases/new",C["blue"],C["lblue"],fa,status=C["green"],icon="🌐")
arrow(kx+384,ky+190,kx+596,ky+190,"“Do this” ▶\n(item or whole card)",C["orange"])
arrow(kx+596,ky+260,kx+384,ky+260,"◀ “Just track it”",C["grey"],ss="dashed")
arrow(kx+1024,ky+190,kx+1236,ky+190,"agent: “show me”\nor ⌘-click a link",C["orange"])
arrow(kx+1236,ky+260,kx+1024,ky+260,"◀ “Ask about this page”",C["grey"],ss="dashed")
arrow(kx+1450,ky+346,kx+190,ky+346,"“Watch this value” — shrink the page to a live widget (CI status, a price, a metric)",C["orange"],bend=110)
text(kx,ky+500,"Rules: identity (id), history and position survive every morph · the agent can morph surfaces with the same verbs the user has · every morph is undoable (⌘Z)",size=18,color=C["grey"],frame=fa)

# =============== FRAME B: TERMINAL-FIRST SWARM =================
BX,BY,BW,BH=AX+AW+120,0,2300,1340
fb=frame(BX,BY,BW,BH,"B · Swarm in the terminal — agents are terminals")
text(BX+40,BY+30,"The swarm lives in the terminal",size=44,frame=fb)
text(BX+40,BY+90,"No separate dashboard. Every subagent is a real terminal session you can watch, type into, split, zoom or kill.\nThe parent's transcript carries a live agent tree; the composer addresses any agent with @name.",size=20,color=C["grey"],frame=fb)
T_BG="#1b1e27"; T_FG="#d8dee9"; T_DIM="#7b8496"; T_HEAD="#262a36"
def term(x,y,w,h,title,lines,status=None,focused=False,fs=15):
    g=[_id()]
    rect(x,y,w,h,stroke=(C["blue"] if focused else "#3b4252"),bg=T_BG,frame=fb,g=g,sw=(3 if focused else 1),rough=0)
    rect(x,y,w,30,stroke="#3b4252",bg=T_HEAD,frame=fb,g=g,sw=1,rough=0,round=None)
    if status: ell(x+12,y+10,10,10,stroke=status,bg=status,frame=fb,g=g,rough=0)
    text(x+30,y+6,title,size=15,color=T_FG,frame=fb,g=g,font=3)
    text(x+w-56,y+6,"⤢ ✕",size=14,color=T_DIM,frame=fb,g=g)
    for i,(l,col) in enumerate(lines):
        text(x+12,y+40+i*fs*1.35,l,size=fs,color=col,frame=fb,g=g,font=3)
    return g
W0,H0=BX+40,BY+170
# window chrome
rect(W0,H0,1560,880,stroke="#3b4252",bg="#11131a",frame=fb,sw=2,rough=0)
text(W0+16,H0+10,"● ● ●   ✦ ship scoped tokens · 4 agents ◐      >_ zsh      +",size=16,color=T_FG,frame=fb,font=3)
# parent pane
G,Y,O,R,V,B_=C["green"],"#f2c94c",C["orange"],"#ff6b6b","#b197fc","#74c0fc"
term(W0+12,H0+44,860,780,"✦ parent · ~/repo",[
 ("▍ ship scoped tokens: api, web, db migration, ci",T_FG),
 ("",T_FG),
 ("I'll split this across folder agents.",T_FG),
 ("● Spawn  api   ~/repo/crates/api   “add /v2/tokens”",B_),
 ("● Spawn  web   ~/repo/web          “settings page”",B_),
 ("● Spawn  db    ~/repo/migrations   “drop legacy col”",B_),
 ("● Spawn  ci    ~/repo/.github      “fix flaky job”",B_),
 ("",T_FG),
 ("┌ agents ─────────────────────────── $1.42 / $5 ─┐",T_DIM),
 ("│ ✦ api  crates/api   ◐ cargo test       61% ctx │",B_),
 ("│ ✦ web  web          ◐ browser :5173    38% ctx │",B_),
 ("│ ✦ db   migrations   ⚠ needs you  [y] [n] [diff]│",O),
 ("│ ✦ ci   .github      ✔ PR #142 · 4m12s          │",G),
 ("└─ click a row to focus · ⌘⇧A all · @name to talk ┘",T_DIM),
 ("",T_FG),
 ("db asks: drop column `legacy_token`? It has 3 readers",O),
 ("left (api/src/auth.rs:88, …). Backup taken.",O),
 ("",T_FG),
 ("Waiting on you for db; others keep going.",T_FG),
],status=V,focused=True,fs=16)
# composer with mention popup
rect(W0+24,H0+740,836,72,stroke=C["blue"],bg="#20242f",frame=fb,sw=2,rough=0)
text(W0+40,H0+752,"@db yes — but keep a view for 30 days▍",size=17,color=T_FG,frame=fb,font=3)
text(W0+40,H0+782,"→ db   ·   ⏎ send to db   ⌥⏎ send to all   Esc cancel",size=13,color=T_DIM,frame=fb,font=3)
rect(W0+40,H0+600,300,130,stroke="#3b4252",bg="#262a36",frame=fb,sw=1,rough=0)
text(W0+52,H0+610,"@ api   ◐ cargo test\n@ web   ◐ browser\n@ db    ⚠ needs you\n@ all   broadcast",size=15,color=T_FG,frame=fb,font=3)
rect(W0+46,H0+653,288,24,stroke=C["blue"],bg="transparent",frame=fb,sw=1,rough=0)
# child panes
term(W0+884,H0+44,664,250,"✦ api · ~/repo/crates/api",[
 ("● Bash  cargo test -p api",T_FG),("  test tokens::scoped ... ok",G),("  test tokens::ttl ... FAILED",R),
 ("● Edit  src/tokens.rs  +6 -2",B_),("  re-running…",T_DIM)],status=B_,fs=15)
term(W0+884,H0+304,664,250,"✦ web · ~/repo/web",[
 ("● Browser  open localhost:5173/settings",T_FG),("  snapshot: 14 elements",T_DIM),("● Edit  src/Tokens.tsx  +48",B_),
 ("● Browser  click “Create token”",T_FG),("  ✓ dialog shows scope + ttl",G)],status=B_,fs=15)
term(W0+884,H0+564,664,260,"✦ db · ~/repo/migrations   ⚠ needs you",[
 ("● Bash  pg_dump tokens > /tmp/backup.sql  ✓",T_FG),("● Edit  0042_drop_legacy.sql  +12",B_),
 ("",T_FG),("⚠ About to run a destructive migration.",O),("  Drop `legacy_token`?  [y] yes  [n] no  [d] diff",O),
 ("  (or answer from the parent with @db)",T_DIM)],status=O,fs=15)
# callouts
cx=W0+1590
text(cx,H0+40,"How it reads",size=26,color=C["dark"],frame=fb)
text(cx,H0+86,"1  Spawn rows are tool rows:\n   click one → focus that pane.\n\n2  The agents block is a live\n   text widget that redraws in\n   place (like htop), so it also\n   works in plain terminals.\n\n3  Children are real panes —\n   type into one to steer it\n   directly, ⌘⇧↩ to zoom it.\n\n4  “Needs you” is a prompt in\n   the child’s own terminal AND\n   a row in the parent: answer\n   in either place.\n\n5  @name routes a message;\n   @all broadcasts; plain text\n   goes to the parent.",size=18,frame=fb)
arrow(cx-8,H0+150,W0+600,H0+300,None,C["blue"],ss="dashed")
arrow(cx-8,H0+520,W0+1420,H0+640,None,C["orange"],ss="dashed")

# mission control + keys
MX,MY=W0,H0+910
text(MX,MY,"⌘⇧A · Mission control",size=26,color=C["dark"],frame=fb)
text(MX,MY+40,"every agent's terminal, live, tiled like Exposé; type to filter, ⏎ to jump, ⌫ to stop one",size=16,color=C["grey"],frame=fb)
tiles=[("✦ api","◐ cargo test",B_),("✦ web","◐ browser",B_),("✦ db","⚠ needs you",O),("✦ ci","✔ done",G),("✦ docs","○ queued",T_DIM)]
for i,(n,st,col) in enumerate(tiles):
    x=MX+i*200; y=MY+70
    rect(x,y,185,90,stroke=col,bg=T_BG,frame=fb,sw=2,rough=0)
    text(x+10,y+8,n,size=15,color=col,frame=fb,font=3)
    text(x+10,y+34,"… test ok\n… FAILED",size=12,color=T_DIM,frame=fb,font=3)
    text(x+10,y+66,st,size=13,color=col,frame=fb,font=3)
KX=MX+1080
text(KX,MY,"Keys & commands",size=26,color=C["dark"],frame=fb)
cmds=[("/spawn <task> [in <folder>]","new folder agent"),("/agents","the live tree"),("@name …  ·  @all …","talk to agents"),("⌥1 … ⌥9","focus an agent pane"),("⌘⇧A","mission control"),("/stop @name · /stop all","kill (asks first)"),("/merge","gather results")]
text(KX,MY+40,"\n".join(c for c,_ in cmds),size=16,frame=fb,font=3)
text(KX+330,MY+40,"\n".join(d for _,d in cmds),size=16,color=C["grey"],frame=fb)
# =============== FRAME E: THE DECK (top bar) =================
EX,EY,EW,EH=BX+BW+120,0,2560,1420
fe=frame(EX,EY,EW,EH,"E · The Deck — subagents live as cards on their tab")
text(EX+40,EY+30,"The Deck",size=48,frame=fe)
text(EX+40,EY+95,"Tabs are tasks; each task's subagents are a small deck of cards docked on its tab in the top bar. Stacked it is a glanceable status strip;\nhovered it fans out; a card drops down as a live terminal you can type into, pins into a split, or flies back into the deck. Nothing leaves the terminal.",size=20,color=C["grey"],frame=fe)
TB="#161922"; TAB="#232734"; FG="#d8dee9"; DIM="#7b8496"
ST={"work":"#4dabf7","need":"#ff922b","done":"#51cf66","err":"#ff6b6b","idle":"#868e96"}
def topbar(x,y,w,label):
    rect(x,y,w,52,stroke="#2b3040",bg=TB,frame=fe,sw=1,rough=0,round={"type":3})
    for i,c in enumerate(["#ff5f57","#febc2e","#28c840"]): ell(x+14+i*18,y+20,11,11,stroke=c,bg=c,frame=fe,rough=0)
    text(x,y-28,label,size=17,color=C["dark"],frame=fe)
def tab(x,y,w,title,active=False):
    rect(x,y+8,w,36,stroke=("#3d4558" if active else TB),bg=(TAB if active else TB),frame=fe,sw=1,rough=0)
    text(x+12,y+16,title,size=15,color=(FG if active else DIM),frame=fe,font=3)
def spines(x,y,states,h=26):
    # stacked deck: offset card edges, front card last
    for i,s_ in enumerate(states):
        rect(x+i*8,y+13,20,h,stroke=ST[s_],bg="#2a2f3d",frame=fe,sw=3,rough=0)
    text(x+len(states)*8+24,y+17,str(len(states)),size=15,color=FG,frame=fe,font=3)
def minicard(x,y,name,folder,st,tail,w=190,h=118,lift=0,glow=False):
    y=y-lift
    rect(x,y,w,h,stroke=ST[st],bg="#1f2330",frame=fe,sw=(3 if glow else 2),rough=0)
    rect(x,y,6,h,stroke=ST[st],bg=ST[st],frame=fe,sw=1,rough=0,round=None)
    text(x+14,y+8,"✦ "+name,size=16,color=ST[st],frame=fe,font=3)
    text(x+14,y+30,folder,size=12,color=DIM,frame=fe,font=3)
    text(x+14,y+52,tail,size=12,color=FG,frame=fe,font=3)

col=[EX+40,EX+890,EX+1740]; row=[EY+210,EY+700]
W=800
# 1 stacked
x,y=col[0],row[0]
topbar(x,y,W,"1 · At rest — a deck of spines on the tab")
tab(x+70,y,250,"✦ ship tokens",True); spines(x+250,y,["done","work","work","need"])
tab(x+340,y,170,">_ zsh"); tab(x+520,y,190,"✦ fix ci"); spines(x+650,y,["work"])
text(x,y+70,"Each card edge is one agent, coloured by state (blue working · orange needs you · green done · red error).\nThe front card is the one that most needs you. Glanceable without hovering — like book spines.",size=16,color=C["grey"],frame=fe)
# 2 fanned
x,y=col[1],row[0]
topbar(x,y,W,"2 · Hover — the deck fans out under the tab")
tab(x+70,y,250,"✦ ship tokens",True); spines(x+250,y,["done","work","work","need"])
cards=[("db","migrations","need","⚠ drop legacy col?"),("api","crates/api","work","◐ cargo test 61%"),("web","web","work","◐ browser :5173"),("ci",".github","done","✔ PR #142")]
for i,(n,f,st,t) in enumerate(cards):
    minicard(x+40+i*185,y+80+abs(i-1.5)*10,n,f,st,t,w=175,h=110)
text(x,y+225,"Fan is a fanned hand (slight arc). Each card shows name · folder · last line of its terminal.\nScroll the wheel over the fan to flip through more cards than fit.",size=16,color=C["grey"],frame=fe)
# 3 peek
x,y=col[2],row[0]
topbar(x,y,W,"3 · Click — peek: the card drops down as a live terminal sheet")
tab(x+70,y,250,"✦ ship tokens",True); spines(x+250,y,["done","work","work","need"])
rect(x+40,y+62,720,300,stroke=ST["work"],bg="#1b1e27",frame=fe,sw=2,rough=0)
text(x+56,y+72,"✦ api · ~/repo/crates/api            ⇩ pin   ↗ tab   ■ stop   ✕",size=15,color=FG,frame=fe,font=3)
text(x+56,y+110,"● Bash  cargo test -p api\n  test tokens::ttl ... FAILED\n● Edit  src/tokens.rs  +6 -2\n  re-running…\n\n▍ use a Duration, not seconds_",size=15,color=FG,frame=fe,font=3)
text(x+40,y+372,"A sheet over the current pane (40% height, spring drop). Type to steer that agent directly.\nEsc / click outside → it slides back into the deck. The parent keeps working underneath.",size=16,color=C["grey"],frame=fe)
# 4 pin / drag
x,y=col[0],row[1]
topbar(x,y,W,"4 · Drag a card down — it becomes a split; drag it up — back into the deck")
tab(x+70,y,250,"✦ ship tokens",True); spines(x+250,y,["done","work","need"])
rect(x+40,y+66,430,250,stroke="#3b4252",bg="#1b1e27",frame=fe,sw=1,rough=0)
text(x+56,y+80,"✦ parent",size=15,color=FG,frame=fe,font=3)
rect(x+480,y+66,280,250,stroke=ST["work"],bg="#1b1e27",frame=fe,sw=2,rough=0,ss="dashed")
text(x+496,y+80,"✦ api  (pinned)",size=15,color=ST["work"],frame=fe,font=3)
minicard(x+330,y+150,"api","crates/api","work","◐ cargo test",w=150,h=80)
arrow(x+262,y+44,x+360,y+146,None,ST["work"])
arrow(x+640,y+64,x+300,y+44,None,C["grey"],ss="dashed")
text(x+560,y+20,"drag up = re-stack",size=14,color=C["grey"],frame=fe)
text(x,y+330,"Drop zones light up: left/right/bottom half → split · on a tab → new tab · off the window → its own window.\nA pinned card leaves a ghost slot in the deck so you always know where it came from.",size=16,color=C["grey"],frame=fe)
# 5 needs you
x,y=col[1],row[1]
topbar(x,y,W,"5 · Needs you — the card pops out of the deck")
tab(x+70,y,250,"✦ ship tokens",True); spines(x+250,y,["done","work","work"])
minicard(x+230,y+58,"db","migrations","need","⚠ drop `legacy_token`?\n  [y] yes  [n] no  [d] diff",w=300,h=118,glow=True)
text(x+540,y+70,"bounces once,\nglows orange,\ntab gets a badge",size=15,color=ST["need"],frame=fe)
text(x,y+200,"Answer right on the popped card ([y]/[n]/[d] are clickable and typeable) — or ignore it: after 5 s it\ntucks back in but stays the front card, and the tab keeps an orange dot. Never steals focus.",size=16,color=C["grey"],frame=fe)
# 6 done pile
x,y=col[2],row[1]
topbar(x,y,W,"6 · Done — finished cards slide to a pile at the end of the deck")
tab(x+70,y,330,"✦ ship tokens",True); spines(x+250,y,["work","work"])
for i in range(3): rect(x+330+i*3,y+15+i*2,22,26,stroke=ST["done"],bg="#22382a",frame=fe,sw=2,rough=0)
text(x+372,y+18,"✔3",size=15,color=ST["done"],frame=fe,font=3)
rect(x+250,y+66,500,170,stroke=ST["done"],bg="#1f2330",frame=fe,sw=2,rough=0)
text(x+266,y+78,"Done · 3 agents · $0.61\n✔ ci    PR #142          [open]\n✔ docs  guide.md +120     [diff]\n✔ web   Tokens.tsx +48    [diff]\n[ Merge all into parent ]   [ Discard ]",size=15,color=FG,frame=fe,font=3)
text(x,y+250,"Click the pile for results. Merge hands every diff/summary back to the parent as one message.\nDiscard archives the agents (their transcripts stay searchable in memory).",size=16,color=C["grey"],frame=fe)

# anatomy + keys + build, bottom band
by=EY+1140
rect(EX+40,by,780,250,stroke=C["violet"],bg=C["lviolet"],frame=fe)
text(EX+60,by+12,"Card anatomy",size=22,color=C["violet"],frame=fe)
text(EX+60,by+50,"edge colour  = state (the only thing visible when stacked)\nheader       = ✦ name · folder · elapsed · cost\nbody         = live tail of its terminal (2–4 lines)\nfooter       = its question when it needs you, else progress\nghost slot   = left behind while pinned elsewhere",size=16,font=3,frame=fe)
rect(EX+860,by,760,250,stroke=C["blue"],bg=C["lblue"],frame=fe)
text(EX+880,by+12,"Keyboard (deck = Cmd-Tab for agents)",size=22,color=C["blue"],frame=fe)
text(EX+880,by+50,"hold ⌃, tap `     fan the deck, step through cards\nrelease ⌃         peek the highlighted card\n⌃` then ↓         pin it as a split\n⌃` then ⌫         stop that agent (asks)\n⌥1…⌥9             peek card n · ⌥0 the done pile",size=16,font=3,frame=fe)
rect(EX+1660,by,860,250,stroke=C["green"],bg=C["lgreen"],frame=fe)
text(EX+1680,by+12,"How it gets built",size=22,color=C["green"],frame=fe)
text(EX+1680,by+50,"• harness `spawn` tool → OSC 7772 spawn → xctx starts a\n  headless terminal session (harness --parent <id> --folder …)\n• headless sessions are Surfaces of size “card”; the deck is\n  their chip strip — the tab status dots/hover cards already exist\n• peek = morph card→sheet; pin = morph card→pane (reuses\n  pop-out-to-split); drag up = morph pane→card",size=16,frame=fe)
# =============== FRAME C: SUBAGENT PATTERNS =================
CX,CY,CW,CH=0,max(AH,1340)+120,3920,1150
fc=frame(CX,CY,CW,CH,"C · Five ways to use subagents")
text(CX+40,CY+30,"Five ways to use subagents",size=44,frame=fc)
text(CX+40,CY+90,"Different jobs want different shapes. All of them are Surfaces on the same board, so the user can always see, steer, stop and merge.",size=20,color=C["grey"],frame=fc)
def panel(i,title,subtitle,color,lcolor):
    x=CX+40+i*770; y=CY+160
    rect(x,y,740,940,stroke=color,bg="#ffffff",frame=fc)
    rect(x,y,740,90,stroke=color,bg=lcolor,frame=fc)
    text(x+20,y+12,title,size=28,color=color,frame=fc)
    text(x+20,y+52,subtitle,size=16,color=C["grey"],frame=fc)
    return x,y+110
# 1 fork in place
x,y=panel(0,"1 · Fork in place","a side question without losing the thread",C["violet"],C["lviolet"])
rect(x+20,y,700,60,stroke=C["grey"],bg=C["lgrey"],frame=fc,sw=1)
text(x+34,y+16,"▍ refactor the parser to stream tokens",size=17,frame=fc)
rect(x+20,y+80,700,120,stroke=C["dark"],bg="#ffffff",frame=fc,sw=1)
text(x+34,y+92,"I'll split Lexer::next into …\n● Edit src/lexer.rs +40 -12",size=17,frame=fc)
rect(x+60,y+220,640,150,stroke=C["violet"],bg=C["lviolet"],frame=fc)
text(x+76,y+232,"⑂ fork: “is `peek()` used anywhere hot?”\n  ✦ sub · reads 9 files · 12s\n  → only in tests; safe to change\n  [ Bring into main thread ]  [ Dismiss ]",size=17,color=C["violet"],frame=fc)
arrow(x+40,y+200,x+56,y+300,None,C["violet"])
text(x+20,y+400,"Select text or a tool row → right-click → “Fork”.\nThe fork runs with a copy of the context, renders as a\ncollapsible card inline, and its answer can be merged\nback as one message — the main turn never stops.",size=18,color=C["dark"],frame=fc)
text(x+20,y+560,"Best for: quick research, “what if”, second opinions.",size=18,color=C["violet"],frame=fc)
rect(x+20,y+620,700,180,stroke=C["violet"],bg="#ffffff",frame=fc,ss="dashed")
text(x+36,y+634,"Variants\n• “Fork ×3” — three approaches, pick the best diff\n• fork from any earlier message (time travel)\n• forks show as chips on the user message they came from",size=17,frame=fc)
# 2 folder focus
x,y=panel(1,"2 · Folder focus","drag a folder, get an agent that lives there",C["teal"],C["lteal"])
rect(x+20,y,300,330,stroke=C["grey"],bg=C["lgrey"],frame=fc,sw=1)
text(x+34,y+12,"📁 repo\n  📁 crates\n    📁 api   ← drag\n    📁 core\n  📁 web\n  📁 docs",size=18,frame=fc,font=3)
arrow(x+250,y+90,x+400,y+90,"drop on\nthe tab bar",C["teal"])
rect(x+410,y+30,300,50,stroke=C["teal"],bg=C["lteal"],frame=fc)
text(x+422,y+42,"✦ api  ◐   ✦ web  ●   +",size=18,color=C["teal"],frame=fc)
text(x+410,y+90,"each folder agent is a tab\nwith its own cwd, memory,\nwidgets and budget",size=16,color=C["grey"],frame=fc)
text(x+20,y+360,"The agent is scoped: it can read the whole repo but only\nwrite inside its folder. The parent sees every folder agent\nas a chip; clicking one jumps to it, hovering shows its\ncard (task · progress · last action · cost).",size=18,frame=fc)
text(x+20,y+500,"Best for: monorepos, long-lived owners (“the web agent”).",size=18,color=C["teal"],frame=fc)
rect(x+20,y+560,700,240,stroke=C["teal"],bg="#ffffff",frame=fc,ss="dashed")
text(x+36,y+574,"The harness side already exists\n• widgets are per-folder JSON → each folder agent\n   gets its own board, the parent reads all of them\n• `ui` tool + OSC 7772 → same cards, new kind “agent”\n• breadcrumb segment → right-click “Spawn agent here”",size=17,frame=fc)
# 3 fan out
x,y=panel(2,"3 · Fan-out / map","one instruction, many items, in parallel",C["blue"],C["lblue"])
rect(x+240,y,260,50,stroke=C["blue"],bg=C["lblue"],frame=fc)
text(x+256,y+12,"“add tests to each crate”",size=17,color=C["blue"],frame=fc)
for j,(n,p,c) in enumerate([("core",1.0,C["green"]),("api",0.7,C["blue"]),("cli",0.4,C["blue"]),("db",0.0,C["orange"]),("web",0.9,C["blue"]),("docs",1.0,C["green"])]):
    xx=x+20+(j%3)*235; yy=y+110+(j//3)*120
    rect(xx,yy,215,95,stroke=c,bg="#ffffff",frame=fc)
    text(xx+12,yy+8,"✦ "+n,size=18,color=c,frame=fc)
    rect(xx+12,yy+44,190,8,stroke=C["grey"],bg=C["lgrey"],frame=fc,sw=1,round=None)
    if p: rect(xx+12,yy+44,190*p,8,stroke=c,bg=c,frame=fc,sw=1,round=None)
    text(xx+12,yy+60,("✔ +12 tests" if p==1 else "⚠ needs you" if p==0 else "running…"),size=14,color=C["grey"],frame=fc)
    arrow(x+370,y+52,xx+107,yy-2,None,C["blue"])
rect(x+120,y+380,500,130,stroke=C["green"],bg=C["lgreen"],frame=fc)
text(x+136,y+392,"Merge → one checklist widget\n☑ core +12   ☑ docs +3   ◐ api   ☐ db ⚠\n[ Open combined diff ]  [ Retry failed ]",size=17,color=C["green"],frame=fc)
arrow(x+370,y+352,x+370,y+376,None,C["green"])
text(x+20,y+540,"Pick items by selecting rows in a widget, files in the tree,\nor lines in the transcript, then “Fan out”. The grid IS the\nprogress view; each tile morphs into a pane on click.",size=18,frame=fc)
text(x+20,y+660,"Best for: migrations, per-file fixes, bulk research.",size=18,color=C["blue"],frame=fc)
text(x+20,y+710,"Guard rails: concurrency limit, shared budget,\nstop-all, results never auto-applied without review.",size=17,color=C["grey"],frame=fc)
# 4 relay
x,y=panel(3,"4 · Relay (pipeline)","specialists hand work down a line",C["orange"],C["lorange"])
roles=[("Planner","spec.md",C["grey"]),("Coder","diff",C["blue"]),("Tester","report",C["green"]),("Reviewer","verdict",C["violet"])]
for j,(n,art,c) in enumerate(roles):
    yy=y+20+j*150
    rect(x+40,yy,240,90,stroke=c,bg="#ffffff",frame=fc)
    text(x+56,yy+14,"✦ "+n,size=22,color=c,frame=fc)
    text(x+56,yy+50,("● done" if j<2 else "◐ running" if j==2 else "○ waiting"),size=15,color=C["grey"],frame=fc)
    if j<3:
        arrow(x+160,yy+92,x+160,yy+146,None,c)
        rect(x+330,yy+95,200,40,stroke=c,bg=C["lgrey"],frame=fc,sw=1)
        text(x+342,yy+104,"📎 "+art,size=16,color=c,frame=fc)
arrow(x+284,y+520,x+284,y+220,None,C["red"],ss="dashed")
text(x+560,y+320,"✗ changes\nrequested →\nback to Coder",size=16,color=C["red"],frame=fc)
text(x+20,y+640,"Artifacts between stages are real files / widgets you\ncan open, edit and approve. Each stage can be a\ndifferent model (cheap planner, strong coder).",size=18,frame=fc)
text(x+20,y+760,"Best for: features with a clear definition of done.",size=18,color=C["orange"],frame=fc)
# 5 watchers
x,y=panel(4,"5 · Watchers (ambient agents)","small agents that keep an eye on something",C["red"],C["lred"])
for j,(n,w,c) in enumerate([("ci-watch","GitHub Actions · main",C["green"]),("log-watch","tail -f server.log",C["orange"]),("price-watch","browser: competitor page",C["blue"])]):
    yy=y+20+j*130
    rect(x+20,yy,330,105,stroke=c,bg="#ffffff",frame=fc)
    text(x+34,yy+10,"👁 "+n,size=19,color=c,frame=fc)
    text(x+34,yy+42,w,size=15,color=C["grey"],frame=fc)
    text(x+34,yy+68,["✔ green 4m ago","⚠ 3 errors/min ↑","△ price −8% today"][j],size=16,frame=fc)
rect(x+400,y+40,320,330,stroke=C["red"],bg=C["lred"],frame=fc)
text(x+416,y+56,"When something trips:\n\n1. the chip turns red\n2. a card slides in:\n   “log-watch: 3 errors/min\n    since deploy 7f3a”\n3. [ Investigate ]  spawns\n   a harness with the log\n   + diff already attached",size=17,color=C["red"],frame=fc)
text(x+20,y+430,"A watcher is a browser or terminal Surface shrunk to\na widget plus a tiny rule (“tell me when…”). It costs\nnothing until it trips: the rule is checked by xctx,\nthe model only wakes up to explain and act.",size=18,frame=fc)
text(x+20,y+580,"Best for: CI, deploys, logs, dashboards, inboxes.",size=18,color=C["red"],frame=fc)

# =============== FRAME D: MODEL + PROTOCOL =================
DX,DY,DW,DH=0,CY+CH+120,3920,900
fd=frame(DX,DY,DW,DH,"D · How it would work")
text(DX+40,DY+30,"How it would work",size=44,frame=fd)
code1='''Surface {
  id:        "fix-ci"            // stable across morphs
  kind:      widget | harness | browser | agent | watcher
  size:      chip | card | pane | window
  owner:     user | agent:<id>   // who may change it
  folder:    ~/repo/crates/api   // scope + store dir
  status:    idle | working | needs_you | error | done
  body:      { checklist | transcript | url | grid | … }
  links:     parent, children    // swarm tree
  budget:    { usd, context }
}'''
rect(DX+40,DY+110,620,420,stroke=C["violet"],bg=C["lviolet"],frame=fd)
text(DX+60,DY+125,code1,size=18,font=3,color=C["dark"],frame=fd)
code2='''harness → xctx   OSC 7772 ; surface ␟ <base64 JSON>
xctx → harness   paste  __xctx_surface__:{"op":…}

ops:  create · update · morph{kind,size}
      move{pane|card|chip} · spawn{agent, folder, task}
      fork{from_msg} · fanout{items, template}
      watch{target, rule} · merge{children} · stop'''
rect(DX+720,DY+110,820,300,stroke=C["blue"],bg=C["lblue"],frame=fd)
text(DX+740,DY+125,code2,size=18,font=3,frame=fd)
text(DX+720,DY+430,"Today’s pieces this grows from:\n• widgets store (per-folder JSON) → becomes the Surface store\n• OSC 7772 widgets / __xctx_widget__ → generalised to surface / __xctx_surface__\n• pop-out to split, drag to terminal, hover previews, preview pane → the morph gestures\n• tab status dots + hover cards → agent chips",size=18,frame=fd)
rows=[("from \\ to","chip","card","pane","window"),("chip","—","click","⌘-click","drag off"),("card","minimize","—","⤢ / drag out","drag off"),("pane","⌘. ","⇱ pin","—","drag off"),("window","—","⇱ pin","drop in pane","—")]
tx,ty=DX+1620,DY+110
text(tx,ty-4,"Size morphs (mouse · keyboard)",size=22,color=C["blue"],frame=fd)
for r,row in enumerate(rows):
    for c_,cell in enumerate(row):
        rect(tx+c_*150,ty+36+r*52,150,52,stroke=C["grey"],bg=(C["lblue"] if r==0 or c_==0 else "#ffffff"),frame=fd,sw=1,round=None)
        text(tx+c_*150+10,ty+50+r*52,cell,size=16,frame=fd)
krows=[("from \\ to","widget","harness","browser"),("widget","—","Do this","Open source"),("harness","Track it","—","Show me"),("browser","Watch value","Ask about page","—")]
ty2=ty+340
text(tx,ty2-4,"Kind morphs (the agent can do these too)",size=22,color=C["orange"],frame=fd)
for r,row in enumerate(krows):
    for c_,cell in enumerate(row):
        rect(tx+c_*180,ty2+36+r*52,180,52,stroke=C["grey"],bg=(C["lorange"] if r==0 or c_==0 else "#ffffff"),frame=fd,sw=1,round=None)
        text(tx+c_*180+10,ty2+50+r*52,cell,size=16,frame=fd)
rect(DX+2580,DY+110,1300,560,stroke=C["green"],bg=C["lgreen"],frame=fd)
text(DX+2600,DY+125,"Build order (each step ships on its own)",size=24,color=C["green"],frame=fd)
text(DX+2600,DY+175,"1. Surface store: widgets → Surface {kind,size}; `morph` op over OSC 7772 / __xctx_surface__\n2. Kind “agent”: a `spawn` tool (task, folder, budget) — children appear as chips + cards\n3. Folder focus: breadcrumb / file-tree “Spawn agent here”, tab per folder agent\n4. The Deck: children as headless terminals docked as cards on their tab — peek · pin · pop · done pile\n   + in-transcript agents block, @name routing, ⌘⇧A mission control\n5. Fork in place: right-click → Fork; merge answer back as one message\n6. Fan-out: select rows / files → template → grid of children → merged checklist\n7. Relay: named roles with artifact hand-offs and a review gate\n8. Watchers: browser/terminal surface + rule checked by xctx, model woken only on trip\n\nAlready done and reused: per-folder widget store · native cards · pop-out to split ·\ndrag to terminal · hover previews · preview pane · tab status dots + hover cards",size=18,frame=fd)
text(DX+40,DY+580,"Principles",size=26,color=C["dark"],frame=fd)
text(DX+40,DY+620,"1. One component, two dials (kind, size) — nothing is a special case.\n2. Everything an agent does is visible as a Surface the user can grab, pause, steer or stop.\n3. The user and the agent share the same verbs; every morph is undoable.\n4. Agents are scoped by folder and budget; destructive steps always surface as “Needs you”.\n5. Glanceable first: status lives in chips, detail one hover away, control one click away.",size=20,frame=fd)

# =============== FRAME F: READ ME + NEXT STEPS =================
FX,FY,FW,FH=DX+DW+120,EY+EH+120,2400,CH+120+DH
ff=frame(FX,FY,FW,FH,"F · Read me — why, decisions, next steps")
text(FX+40,FY+30,"Read me first",size=48,frame=ff)
def box(x,y,w,h,title,body,color,lcolor,size=19):
    rect(x,y,w,h,stroke=color,bg=lcolor,frame=ff)
    text(x+24,y+18,title,size=28,color=color,frame=ff)
    text(x+24,y+68,body,size=size,frame=ff)
L=FX+40; R=FX+1220; Wd=1140
box(L,FY+110,Wd,520,"What this board is",
"A design exploration for the next stage of xctx + harness: one UI component that can be a\nwidget, an agent (harness) or a browser, and subagents that live inside the terminal.\n\nHow to read it\nA · One Surface — the component: two dials, KIND and SIZE, and the gestures that turn them.\nB · Swarm in the terminal — subagents are real terminals; the parent's transcript shows a live\n     agents block; @name in the composer talks to one agent.\nE · The Deck — the recommended home for subagents: cards docked on their task's tab.\nC · Five ways to use subagents — fork, folder focus, fan-out, relay, watchers.\nD · How it would work — the Surface model, the protocol, morph tables, principles, build order.\nF · This frame — why, open decisions, milestones, risks.\n\nNothing here is built yet. What already exists and gets reused: per-folder widget store, native\nwidget cards, pop-out to split, drag to terminal, hover previews, preview pane, tab status dots\nand hover cards (all merged to main on 2026-12-15).",C["dark"],C["lgrey"])
box(L,FY+670,Wd,560,"Why the Deck (recommendation)",
"• It stays in the terminal. Subagents are terminal sessions, not a dashboard; you can always\n  look at, type into, split or kill the real thing.\n• Agents stay next to their task. The deck is docked on the tab that owns them, so a tab reads\n  as “this task and the agents working on it”.\n• Status is free. Stacked, the card edges are a colour-coded strip (working, needs you, done,\n  error) visible without hovering — the same glance cost as today's tab dots.\n• One gesture between background and foreground. Peek (sheet), pin (split), re-stack (drag up)\n  are morphs of one Surface, so nothing is lost or duplicated when an agent moves.\n• It scales. Four agents fit in the spines; forty fan out with the wheel; mission control (⌘⇧A)\n  shows them all; the done pile keeps finished work out of the way until you merge it.\n• It reuses what exists: tab status dots, hover cards, pop-out to split, native cards.\n\nFrame B's ideas are kept inside it: the agents block in the parent transcript and @name routing\nare the text view of the same deck.",C["teal"],C["lteal"])
box(L,FY+1270,Wd,560,"Open decisions (need an answer before building)",
"1. Peek size: a sheet over the current pane (best for typing) or a popover under the tab\n   (best for glancing)? Proposal: sheet, with the popover as the hover state.\n2. Deck scope: one deck per tab only, or also a global deck for agents not tied to a tab\n   (watchers, long-running owners)? Proposal: per tab, plus watchers in a global deck at the\n   right end of the bar.\n3. Default budget per subagent (money and context) and what happens at the limit: pause\n   and ask, or stop. Proposal: pause and surface as “needs you”.\n4. Write scope: may a folder agent write outside its folder? Proposal: read anywhere, write\n   only inside; anything else is a “needs you”.\n5. Merge semantics: does “merge” apply diffs automatically or hand them to the parent to\n   review? Proposal: hand them over; the parent (or you) applies.\n6. Persistence: do subagents survive closing the app (resume like sessions do today)?",C["orange"],C["lorange"])
box(R,FY+110,Wd,1320,"Next steps — milestones",
"Each ships on its own, behind no flag, with tests and a screenshot check.\n\nS-1 Surface store (harness)\n   widgets → Surface {id, kind, size, owner, folder, status, body, links, budget}; keep the\n   per-folder JSON files; `ui` tool learns `morph`. Done when: existing widgets still work and\n   a widget can be turned into a harness pane and back, with its id kept.\nS-2 Spawn + headless sessions (harness + xctx)\n   `spawn` tool (task, folder, budget); OSC 7772 spawn; xctx starts a terminal session that is\n   not in the layout, running `harness --parent <id> --folder <dir>`. Done when: a parent spawns\n   two children, both run, both are listed by /agents.\nS-3 The Deck (xctx)\n   spines on the tab, fan on hover, peek sheet, pin by drag, re-stack, needs-you pop, done pile,\n   ⌃` cycling. Done when: every state in frame E is reachable by mouse and keyboard, with GPUI\n   tests and rig screenshots.\nS-4 Talking to agents (harness)\n   live agents block in the parent transcript, @name / @all routing in the composer, answers to\n   needs-you from either place. Done when: a needs-you question can be answered from the parent.\nS-5 Mission control (xctx) — ⌘⇧A grid of live agent terminals, filter, jump, stop.\nS-6 Fork in place — right-click → Fork on a message or tool row; merge the answer back.\nS-7 Fan-out — select rows/files → template → grid of children → merged checklist.\nS-8 Relay — named roles, artifact hand-offs, review gate back to the coder.\nS-9 Watchers — a browser/terminal Surface plus a rule checked by xctx; model woken on trip.\n\nOrder: S-1 → S-2 → S-3 → S-4 are the core; S-5…S-9 in any order after.",C["green"],C["lgreen"],size=18)
box(R,FY+1470,Wd,360,"Risks and how the design limits them",
"• Cost runaway → per-agent and per-swarm budgets, shown on every card; pause at the limit.\n• Agents editing the same files → folder write scope; conflicts surface as needs-you.\n• Too much noise → stacked spines by default; only needs-you ever pops; nothing steals focus.\n• Lost work → finished agents go to the done pile; transcripts stay searchable in memory.\n• Destructive steps → always a needs-you prompt, answerable in the child or the parent.",C["red"],C["lred"])
doc={"type":"excalidraw","version":2,"source":"https://excalidraw.com","elements":E,
     "appState":{"viewBackgroundColor":"#ffffff","gridSize":None,"currentItemFontFamily":5},"files":{}}
json.dump(doc,open(sys.argv[1],"w"),indent=1)
print(len(E),"elements")

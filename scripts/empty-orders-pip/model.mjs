// Offline character rig. Sample local joints in Three.js and render them in Blender.
import * as THREE from 'three'
import { writeFileSync } from 'node:fs'
const {Vector3, Quaternion, Euler, MathUtils, SphereGeometry, TubeGeometry, CatmullRomCurve3} = THREE
const point = (x=0,y=0,z=0) => new Vector3(x,y,z)
const rotation = (x=0,y=0,z=0) => new Quaternion().setFromEuler(new Euler(x,y,z,'ZXY'))
const up = point(0,0,1)
const night = process.argv.includes('--night')
const parts = []
const fps = 25
const round = v => Math.round(v * 1e5) / 1e5
const vec = v => {
  const values = v.toArray().map(round)
  if (!values.every(Number.isFinite)) throw Error('Invalid pose coordinates')
  return values
}
const smooth = (x, a, b) => MathUtils.smootherstep(x, a, b)
const sides = [-1,1]
const scale3 = (x=1,y=x,z=x) => point(x,y,z)

function item(position,rot=rotation(),scale=scale3()) {
  return { position, rot, scale }
}
function child(parent,offset,q=rotation(),scale=scale3()){
  const {position,rot}=parent
  return item(offset.multiply(parent.scale).applyQuaternion(rot).add(position),rot.clone().multiply(q),scale.multiply(parent.scale))
}
function between(from,to,radius,overlap){
  const delta=to.clone().sub(from)
  const dist=delta.length()
  return item(from.clone().lerp(to,.5),new Quaternion().setFromUnitVectors(up,delta.normalize()),
    scale3(radius,radius,.5*dist+overlap))
}

function frame(p={}) {
  const {turn=0,nod=0,tilt=0,x=0,jump=0,squash=0}=p
  const root=item(point(x+.24*tilt,-.05,1.436+jump-.78*squash-.08*Math.abs(nod)),
    rotation(nod,tilt,turn+(p.pivot||0)),scale3(1+.43*squash,1+.3*squash,1-squash))
  return {step:0,wrist:0,ripple:0,open:1,reach:0,tap:0,wave:0,flick:0,oh:0,phase:0,walk:0,turn,tilt,x,jump,...p,root}
}
// A film strip of unique poses. A hold or a returning gesture reuses its original frame.
const poses=[], clips={}, ids=new Map()
const poseId = params => {
  const key=JSON.stringify(Object.entries(params).filter(([k,v])=>v!==(k==='open'?1:0)).sort())
  if (!ids.has(key)) {
    ids.set(key,poses.length)
    poses.push(frame(params))
  }
  return ids.get(key)
}
const rest=poseId({})
const tick=1000/fps
function act(name, build){
  const clip=[]
  let current={}
  function hold(ms){clip.push([poseId(current),ms])}
  function move(n,target,curve=t=>smooth(t,0,1)){
    const start=current
    const props=new Set([...Object.keys(start),...Object.keys(target)])
    for(let i=1;i<=n;i++){
      const t=curve(i/n)
      current={}
      for(const k of props){
        const a=start[k]??(k==='open'?1:0), b=target[k]??(k==='open'?1:0)
        current[k]=round(a+(b-a)*t)
      }
      hold(tick)
    }
    current=target
  }
  build(move,hold)
  clips[name]=clip
}
const blink = { open:.001 }
act('knock',(move,hold)=>{
  const windup={turn:.145,tilt:.075,tap:.31,oh:1}
  const touch={turn:.045,tilt:.04,tap:1,oh:1}
  move(7,windup)
  for (let i=0;i<2;i++){
    move(4,touch,t=>t*t)
    move(4,{...touch,ripple:.85},t=>1-(1-t)**2)
    move(4,windup)
    hold(110)
  }
  hold(440)
  move(7,{})
})
act('search',(move,hold)=>{
  const left={turn:-.68,tilt:-.18,x:-.115,nod:-.055,oh:1}
  const right={turn:.65,tilt:.19,x:.105,nod:-.025,oh:1}
  move(3,blink)
  move(9,left)
  hold(610)
  move(8,{})
  move(8,right)
  hold(540)
  move(8,{})
  move(3,blink)
  move(3,{})
})
act('escape',(move,hold)=>{
  const up={nod:-.27,oh:1}
  const ready={...blink,squash:.19,reach:-.18,nod:.11,flick:-.16}
  move(7,up)
  hold(400)
  move(6,ready)
  hold(110)
  // Ballistic takeoff, reach for the top, then settle on both feet.
  move(4,{jump:.288,reach:1,oh:1,flick:.18},t=>1-(1-t)**1.5)
  move(3,{jump:.376,reach:1.18,oh:1,flick:.3},t=>1-(1-t)**2)
  move(4,{jump:0,reach:.65,oh:1},t=>t*t)
  move(3,{...blink,squash:.17,flick:-.24})
  move(3,{squash:-.035,oh:1,flick:.09})
  move(4,{})
  hold(310)
  move(3,blink)
  move(3,{})
})
act('nap',(move,hold)=>{
  const droop={...blink,nod:.24,tilt:-.165,squash:.124}
  const inhale={...blink,nod:.19,tilt:-.145,squash:.067,oh:1}
  move(8,droop)
  hold(450)
  for(let i=0;i<2;i++){
    move(10,inhale)
    hold(230)
    move(10,droop)
    hold(260)
  }
  move(4,{oh:1,reach:.66,nod:-.09,squash:-.038,flick:.19})
  hold(370)
  move(6,{})
})
act('wave',(move,hold)=>{
  const hello={wave:1,tilt:-.16,turn:.12}
  const sway={...hello,wave:1.16,wrist:.35,tilt:-.082}
  move(7,hello)
  for(let i=0;i<3;i++){
    move(5,sway)
    move(5,hello)
  }
  hold(300)
  move(7,{})
})
act('dance',(move,hold)=>{
  const step=side=>({tilt:.275*side,x:.13*side,step:1,reach:.46,turn:side*.32,flick:.28*side,...blink})
  const down={...blink,squash:.095}
  move(5,down)
  for(let i=0;i<2;i++){
    for(const side of [-1,1]){
      move(6,step(side))
      hold(120)
      move(6,down)
    }
  }
  move(5,{})
})

// Author both turns in 3D so the light and the tufts never flip sides.
for (const side of [1,-1]) {
  const yaw=side*1.15
  act(side===1?'turnRight':'turnLeft',move=>move(6,{turn:yaw,walk:1}))
  // One full stride. Each foot contact advances .42 Blender units.
  clips[side===1?'walkRight':'walkLeft']=Array.from({length:12},(_,i)=>{
    const phase=i/12
    const step=phase*2*Math.PI
    const bob=Math.sin(step)**2
    return [poseId({turn:yaw+.075*Math.sin(step),phase,walk:1,
      jump:.043*bob,tilt:.067*Math.sin(step),flick:.13*Math.sin(step*2)}),tick]
  })
}

// Keep new gestures after the walk cycles to preserve the original pose indices.
act('peekaboo',(move,hold)=>{
  const hide={cover:1,nod:.14,squash:.065,...blink}
  move(7,hide)
  hold(510)
  move(6,{cover:1,peek:1,tilt:-.16,turn:.13,oh:1})
  hold(640)
  move(6,hide)
  hold(220)
  move(5,{reach:.91,squash:-.04,flick:.15})
  hold(320)
  move(6,{})
})
act('clap',(move,hold)=>{
  const ready={clap:.46,reach:.25}
  const touch={clap:1,squash:.07,nod:.08,...blink}
  move(6,ready)
  for(let i=0;i<3;i++){
    move(4,touch,t=>t*t)
    hold(45)
    move(5,ready,t=>1-(1-t)**2)
    hold(i===1?190:55)
  }
  move(6,{})
})
act('sneeze',(move,hold)=>{
  const inhale={nod:-.28,squash:-.058,oh:1,reach:.19,open:.37}
  move(8,inhale)
  hold(260)
  move(3,{...blink,nod:.43,squash:.19,flick:-.4,clap:.68,oh:1},t=>t*t)
  hold(110)
  move(5,{nod:-.12,squash:-.03,flick:.25,oh:1,reach:.25})
  hold(250)
  move(7,{})
})
act('balance',(move,hold)=>{
  const lean={tilt:.37,x:.24,step:1,reach:.47,flick:-.21}
  const wobble={...lean,tilt:.55,x:.29,reach:.8,oh:1,flick:.22}
  move(9,lean)
  hold(360)
  for(let i=0;i<2;i++){
    move(4,wobble)
    move(4,lean)
  }
  hold(270)
  move(8,{})
})
act('spin',(move,hold)=>{
  const windup={turn:-.43,squash:.11,reach:.26}
  move(6,windup)
  hold(100)
  // One airborne pirouette. Turn the feet with the body and land looking forward.
  const steps=17
  for(let i=1;i<=steps;i++){
    const t=i/steps
    const arc=4*t*(1-t)
    move(1,{turn:windup.turn*(1-t)**3,pivot:smooth(t,0,1)*2*Math.PI,
      jump:.31*arc,reach:.26+.42*arc,squash:.11*(1-arc),flick:-.21*arc})
  }
  move(0,{squash:.11,reach:.26}) // Wrap 360 degrees without rewinding the turn.
  move(6,{})
})
const mesh = (name,mat,geom,pose) => {
  const motion = pose ? poses.map(p=>{
    const {position,rot,scale}=pose(p)
    return [vec(position),vec(rot),vec(scale)]
  }) : []
  parts.push({ name, mat, xyz:Array.from(geom.attributes.position.array,round),
    faces:Array.from(geom.index.array), motion })
  geom.dispose()
}
const ball = (name,mat,pose) => mesh(name,mat,new SphereGeometry(1,32,20),pose)
const line = (name,mat,points,r,pose) =>
  mesh(name,mat,new TubeGeometry(new CatmullRomCurve3(points),16,r,10,false),pose)
// A pear-shaped body, soft tufts and little tangerine feet.
const body = new SphereGeometry(1,64,44)
const a = body.attributes.position
for (let i=0; i<a.count; i++){
  const z=a.getZ(i), taper=1-.092*z
  a.setXYZ(i,.855*a.getX(i)*taper,.73*a.getY(i)*taper,.85*z)
}
mesh('Pip','lemon',body,s=>s.root)
// Wrap the gold inlay over the pear-shaped forehead in local coordinates.
// It follows the same squashes, turns and spins as the face.
if (night) {
  const inlay = (name, shape, cx, cz, angle=0) => {
    const geom = new THREE.ShapeGeometry(shape, 28)
    geom.rotateZ(angle)
    const points = geom.attributes.position
    for (let i=0; i<points.count; i++) {
      const x=cx+points.getX(i), z=cz+points.getY(i)
      const taper=1-.092*z/.85
      const depth=.73*taper*Math.sqrt(1-(z/.85)**2-(x/(.855*taper))**2)
      points.setXYZ(i,x,-depth-.012,z)
    }
    mesh(name,'starlight',geom,s=>s.root)
  }
  const moon=new THREE.Shape()
  const r=.149, offset=.49, inner=.87
  const a=Math.acos((1+offset**2-inner**2)/(2*offset))
  const b=Math.acos((Math.cos(a)-offset)/inner)
  moon.absarc(0,0,r,a,2*Math.PI-a,false)
  moon.absarc(r*offset,0,r*inner,2*Math.PI-b,b,true)
  inlay('Crescent',moon,-.018,.478,.54)
  for (const [x,z,radius] of [[.135,.50,.064],[-.235,.395,.042],[.235,.405,.027]]) {
    const star=new THREE.Shape()
    for (let i=0;i<8;i++) {
      const dist=radius*(i%2 ? .34 : 1)
      star[i ? 'lineTo' : 'moveTo'](.78*dist*Math.cos(i*Math.PI/4),dist*Math.sin(i*Math.PI/4))
    }
    inlay('Twinkle '+x,star,x,z)
  }
}

for (const side of sides) {
  ball('Tuft '+side,night?'starlight':'lemon',s=>child(s.root,point(side*.139,0,2.25-1.43+(side>0?-.013:.085)),
    rotation(-.16,side*(side>0?.93:.48)+s.flick),scale3(.132,.137,side>0?.24:.28)))
  // During stance the foot travels back at the speed of the ground.
  ball('Foot '+side,'orange',s=>{
    const phase=(s.phase+(side===1?.5:0))%1
    const lift=phase<.5?0:Math.sin((phase-.5)*2*Math.PI)*s.walk
    const stride=phase<.5?(.5-phase*2):smooth(phase,.5,1)-.5
    const p=point(side*.365,-.28+.13*s.walk-.42*stride*s.walk,
      .664+s.jump*.88+s.step*Math.max(0,-side*s.tilt)*.56+.146*lift)
    const yaw=Math.sign(s.turn)*1.15*s.walk+(s.pivot||0)
    p.applyAxisAngle(up,yaw).add(point(s.x,0,0))
    return item(p,rotation(.06+s.jump*.5+.26*lift,0,side*.19+yaw),scale3(.27,.345,.166))
  })
  // Oval eyes, painted cheek dots and catchlights follow the local head rotation.
  const eye=s=>child(s.root,point(side*.335,-.631,.095), rotation(-.08,0,side*.35))
  ball('Eye '+side,'ink',s=>child(eye(s),point(),rotation(),scale3(.126,.087*s.open,.172*s.open)))
  ball('Glint '+side,'pearl',s=>child(eye(s),point(-.037,-.080*s.open,.057*s.open),
    rotation(),scale3(.031*s.open)))
  ball('Cheek '+side,'rose',s=>child(s.root,point(side*.53,-.58,-.143),
    rotation(.07,0,side*.57),scale3(.113,.035,.065)))
  line('Sleeping eye '+side,'ink',[point(-.12,.009,.02),point(0,0,-.016),point(.12,.009,.02)],.019,
    s=>child(eye(s),point(0,-.023,0),rotation(),scale3(.001+1-s.open)))
  const hand=s=>{
    const tap=side===1?s.tap:0
    const high=s.reach
    const lift=high+(side===1?s.wave:0)
    const p=child(s.root,point(side*(.83+.09*lift),-.32+s.walk*side*.24*Math.cos(s.phase*2*Math.PI),-.228+.71*lift)).position
    // Swing the paws out in front of the cheeks instead of through the body.
    if(s.cover || s.clap){
      const amount=s.cover||s.clap
      const peek=side===1 && s.peek ? s.peek : 0
      const target=s.cover ? point(side*(.335+.43*peek),-.84,.095-.32*peek)
        : point(side*.188,-.92,-.25)
      p.lerp(child(s.root,target).position,amount)
      p.y-=.15*Math.sin(Math.PI*amount)
    }
    if(side===1) p.x-=s.wrist
    p.lerp(point(.733,-1.073,1.56),tap)
    return p
  }
  ball('Arm '+side,'lemon',s=>between(child(s.root,point(side*.638,-.15,-.061)).position,hand(s),.153,.06))
  ball('Paw '+side,'lemon',s=>item(hand(s),rotation(-.23,side*.23),scale3(.194,.203,.229)))
}
line('Smile','ink',[point(-.098,0,.012),point(-.053,0,-.025),point(0,0,-.041),point(.053,0,-.025),point(.098,0,.012)],
  .019,s=>child(s.root,point(0,-.736,-.048),rotation(),scale3(1.001-s.oh)))
ball('Ooh','ink',s=>child(s.root,point(0,-.725,-.073),rotation(),scale3(.073,.035,.087).multiplyScalar(.001+s.oh)))

// The highlight follows contact with the inside of the display.
mesh('Tap','pearl',new THREE.TorusGeometry(1,.041,8,48),s=>{
  const size=s.ripple>0 && s.tap===1 ? .12+.34*s.ripple : .0001
  return item(point(.77,-1.29,1.57),rotation(Math.PI/2),scale3(size))
})

const study=[1,12,31,66,87,118,129,145]
writeFileSync('pip.json',JSON.stringify({night,fps,frames:poses.length,parts,clips,study,rest}))
console.log(parts.length+' meshes, '+poses.length+' poses at '+fps+' fps')

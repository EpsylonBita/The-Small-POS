// A single small lens. All distances are in resting radii, y points up.
export const liquidFragment = `#version 300 es
precision highp float;
uniform float time;
uniform float night;
uniform float size;
uniform vec2 lag;
uniform vec2 strain;
uniform vec2 current;
uniform vec2 wake;
uniform vec3 tap;
uniform vec2 screenPos;
uniform vec3 barLight;
uniform vec2 swirl; // angular displacement, residual wave energy
out vec4 pixel;

// Composite reflected light in premultiplied colour. A transparent pixel
// stays black even when the WebView moves this canvas to its own layer.
vec4 glaze(vec4 base, vec3 color, float strength) {
  return mix(base,vec4(color,1.),clamp(strength,0.,1.));
}
float arc(vec2 direction,float angle,float width) {
  vec2 delta=direction-vec2(cos(angle),sin(angle));
  return exp(-dot(delta,delta)/(width*width));
}

float sq(float x) { return x*x; }
float sat(float x) { return clamp(x,0.,1.); }
mat2 roll(float a) { float c=cos(a),s=sin(a); return mat2(c,s,-s,c); }
float beam(float d, float w) { return exp(-sq(d / w)); }
float bell(vec2 p, vec2 r) { vec2 v=p/r; return exp(-dot(v,v)); }

// Air pockets slip behind the front surface. The lower caustic and the
// pin light on the opposite side follow each pocket as it drifts.
vec4 pocket(vec4 base,vec2 q,vec2 center,float radius,vec3 lightColor) {
  vec2 h=(q-center)/radius;
  float d2=dot(h,h);
  if(d2>2.56) return base;
  float aa=2./(size*radius);
  float coverage=1.-smoothstep(1.-aa,1.+aa,sqrt(d2));
  float light=bell(h-vec2(-.31,.43),vec2(.36,.23)+.36*aa);
  float bounce=beam(length(h-vec2(.04,.24))-.94,.21+.34*aa)*sat(.42-h.y);
  vec3 glass=mix(vec3(.07),lightColor,.38*(1.-h.y));
  glass=mix(glass,vec3(.93,.97,1.),sat(1.65*light+.92*bounce));
  return glaze(base,glass,coverage*(.57+.32*sat(light+bounce)));
}

// Signed distance to the rounded plus, used only for coverage.
float plusDistance(vec2 p) {
  vec2 a=p-vec2(clamp(p.x,-.38,.38),0.);
  vec2 b=p-vec2(0.,clamp(p.y,-.38,.38));
  float x=length(a), y=length(b);
  float h=sat(.5+.5*(y-x)/.108);
  return mix(y,x,h)-.142-.108*h*(1.-h);
}

void main() {
  float t = time;
  vec2 p = (gl_FragCoord.xy / size - .5) * 4.;
  float age = tap.z;
  float reform = smoothstep(.265,.445,age);
  float visible = 1.-smoothstep(.078,.098,age)+reform;
  float swelling = 1.-.84*(1.-reform)*step(.15,age)
    +.08*sin(43.*(age-.405))*beam(age-.433,.067);
  // Invert the volume-preserving Blender study in the pull direction.
  // The displaced back half narrows more strongly than the leading nose.
  vec2 world=(p-.13*lag+vec2(0.,.23)*(1.-reform)*step(.15,age))/swelling;
  float pull=length(wake);
  vec2 axis=wake/max(.001,pull);
  vec2 s=.43*strain;
  mat2 unstrain=mat2(1.-s.x,-s.y,-s.y,1.+s.x)/sqrt(1.-dot(s,s));
  vec2 u=unstrain*world;
  float trail=max(0.,dot(u,axis));
  float b=trail;
  for(int i=0;i<3;i++){
    b-=(b+.323*pull*sq(b*b)-trail)/(1.+1.292*pull*b*b*b);
  }
  u-=axis*(trail-b);
  vec2 across=u-axis*dot(u,axis);
  float pinch=.52*pull*sat(b*b);
  u+=across*pinch/(1.-pinch);
  float r=length(u);
  vec2 dir=u/max(.001,r);
  float theta=atan(dir.y,dir.x+.00001);
  // A dent travels around the surface after a turn. Opposite crests
  // and troughs keep the volume nearly constant as the energy decays.
  float sway=1.73*t+swirl.x;
  float ripple=.6-1.34*t+.64*swirl.x;
  float idle=.5+.5*sin(1.13*t+.7*cos(.74*t));
  float surge=swirl.y;
  float amplitude=.47+.53*idle+.82*surge;
  float wave=2.*theta+sway;
  float capillary=.036*sin(wave)+.018*cos(3.*theta+ripple)
    +.011*sin(4.*theta+2.63*t-.84*swirl.x);
  float crest=arc(dir,2.6-1.58*t+swirl.x,.37);
  float radius=.968+amplitude*(capillary-.056*(crest-.105));
  float d=r-radius;
  // Only the liquid's silhouette controls coverage at the edge.
  float aa=max(2./size,.5*fwidth(d));
  float border=1.-smoothstep(-aa,aa,d);

  // A puncture rolls up the film, leaving a final crescent opposite the tap.
  // The displaced centre also gives central taps a direction of travel.
  float puncture=0., hole=1.;
  if(age>=0. && age<.1) {
    float progress=age/.094;
    float offset=length(tap.xy);
    vec2 origin=world-tap.xy*(1.+.44*progress/max(.001,offset));
    float az=atan(origin.y,origin.x+.00001);
    hole=length(origin)-(1.44+offset)*progress
      *(1.+.019*sin(5.*az)+.012*cos(9.*az));
    puncture=smoothstep(0.,.012,age);
    border*=smoothstep(-.018,.018,hole);
  }
  if (d>.06 || visible<.001) {
    pixel=vec4(0.);
    return;
  }

  vec2 q=u/radius;
  // An off-centre eddy shears the inner film. The current keeps
  // flowing for a moment after the outer surface has sprung back.
  vec2 vortex=vec2(-.45,.12)+.12*vec2(sin(sway),cos(ripple));
  vec2 delta=q-vortex;
  float twist=(.34*idle+.85*surge)*exp(-3.2*dot(delta,delta));
  vec2 v=vortex+roll(twist)*delta-.20*current;
  float flow=sin(v.x*5.1+v.y*3.4+t*2.23+.8*sin(v.y*5.-t))
    +.55*cos(v.y*8.6-v.x*2.7-1.68*t);
  // Advect the translucent symbol through the same water. Pressure bends
  // the free ends more than the join and reverses with the drag.
  vec2 bend=.106*lag+.235*wake+.047*current;
  vec2 flex=bend+.087*vec2(cos(ripple),sin(sway))*(.64+.36*idle);
  vec2 cut=roll(.072*sin(sway)+.085*swirl.x)*(.968*q);
  cut+=.34*(roll(twist)*delta-delta);
  vec2 tips=smoothstep(vec2(.052),vec2(.52),abs(cut));
  cut-=flex*tips.yx+.34*bend*tips;
  float edge=plusDistance(cut);
  float feather=.5*fwidth(edge)+.004;
  float symbol=1.-smoothstep(-feather,feather,edge);
  float depth=sqrt(max(.0002,1.-dot(q,q)));
  float height=.74*depth + .008*flow
    + .037*puncture*beam(hole,.046);
  vec2 slope=vec2(dFdx(height),dFdy(height))*size*.25;
  vec3 n=normalize(vec3(-slope,1.));
  vec3 eye=vec3(0.,0.,1.);
  vec3 ray=refract(-eye,n,1./1.333);
  vec2 bed=v+ray.xy*(.46+depth*.44);

  // The transparent lens below this canvas folds the live backdrop
  // into the rim. Shade the reflected light, leaving the water clear.
  float rho=r/radius;
  float inward=1.-rho;
  vec3 reflection=reflect(-eye,n);
  vec2 view=screenPos+.30*current;
  float sweep=.42*sin(sway*.64)+.55*view.x+.27*lag.x;
  float tide=sin(wave)+.48*flow+twist;
  // Only a narrow, antialiased line catches light at grazing angles.
  // The highlights farther in are separate reflections, not a solid bevel.
  float edgeLight=beam(inward-.016,max(.014,aa));
  // Broad window above, warm toolbar opposite. Relative contribution
  // varies with the position of the launcher and each local normal.
  vec3 white=vec3(1.);
  vec3 windowLight=vec3(.87,.94,1.);
  vec3 warm=mix(barLight,white,.65);
  float facing=dot(reflection.xy,vec2(.23,.42))+.38*reflection.z;
  float exposure=smoothstep(-.72,.79,facing+.82*view.y-.68*view.x+.48*tide+.37*lag.y);
  vec3 source=mix(windowLight,warm,exposure);
  vec3 shadow=source*.14;
  vec3 glow=mix(source,white,.24);
  vec4 film=vec4(0.);
  float sheen=sat(.39+.35*n.y+.18*flow);
  film=glaze(film,source,.018+.057*sheen);

  // Opposite arcs fade in and out as the surface rolls. On a black
  // background a little reflected light is enough to show the silhouette.
  float angle=2.19+.39*sweep;
  float upper=arc(dir,angle,.45);
  float near=arc(dir,angle+.09,.12);
  float lower=arc(dir,-2.28+.31*sin(.94*t+.7)+.34*view.y,.43);
  float side=arc(dir,.78-.28*sweep,.38);
  float flare=.5+.5*sin(t*1.54-.5);
  float incident=sat(.34+.26*tide+.34*upper+.43*lower);
  vec3 rim=mix(shadow,glow,night);
  float strength=mix(.46,.29,night)*(.37+incident);
  film=glaze(film,rim,edgeLight*strength);
  film=glaze(film,white,edgeLight*(near+.55*lower+.25*side));

  float ribbon=beam(inward-.064-.015*tide,.019);
  film=glaze(film,source,ribbon*(.38*lower+.21*upper+.19*side));
  float sheet=beam(inward-.166-.029*flow-.04*twist,.031);
  float spark=arc(dir,angle+.09,.074)*beam(inward-.155-.027*flow,.042);
  float back=arc(dir,-.52-.41*sweep,.27)*beam(inward-.113-.022*tide,.023);
  film=glaze(film,glow,back*(.24+.25*flare)+sheet*(.22*upper+.36*side));
  film=glaze(film,white,sheet*.4*near+spark*.94);

  // The same window reflection passes through the drop and the plus.
  vec2 windowDir=vec2(cos(angle),sin(angle));
  float band=beam(dot(bed,windowDir)-.31*sweep+.038*flow,.091);
  float curl=beam(length(delta)-.3-.081*flow,.036)*twist;
  film=glaze(film,glow,.42*curl);
  film=glaze(film,glow,band*.055);

  // Focus the light unevenly through the arms, leaving the centre clear.
  // The moving highlights break up with the flow, without an outline.
  float path=dot(bed,windowDir)+.042*flow-.23*sweep;
  float caustic=beam(path-.043,.070)+.52*beam(path+.26,.047);
  float pool=sat(.48+.34*flow+.29*sin(6.*q.y+sway));
  float tip=smoothstep(.26,.54,length(cut));
  vec3 sun=mix(barLight,white,.39);
  float warmth=smoothstep(-.56,.46,path+.22*flow+.11);
  vec3 reflected=mix(vec3(.60,.86,1.),sun,warmth);
  vec3 transmitted=mix(vec3(.055,.34,.46),sun*vec3(.62,.39,.08),warmth);
  float density=.155+.117*pool+.076*tip+.058*caustic;
  film=glaze(film,mix(transmitted,reflected,night),symbol*(density+.245*(1.-night)));
  float focus=beam(edge+.017,.013)*sat(.74*pool+.54*caustic-.33);
  film=glaze(film,mix(reflected,white,.48),symbol*(.23*caustic+.51*focus));

  // A few unequal air pockets drift independently, clear of the symbol.
  if(rho>.36 && rho<.91) {
    vec2 air=roll(.38*t+.49*swirl.x+.19*sin(sway))*(v+.13*current);
    vec4 clearFilm=film;
    film=pocket(film,air,vec2(.472+.042*sin(1.52*t),-.40+.049*sin(.94*t)),.075,source);
    film=pocket(film,air,vec2(.58+.041*sin(t+.9),-.235+.039*cos(t*1.22)),.032,source);
    film=pocket(film,air,vec2(-.44+.031*cos(.93*t),.385+.049*sin(1.28*t)),.05,source);
    film=pocket(film,air,vec2(-.32+.028*sin(1.42*t),.53+.024*sin(t)),.025,source);
    film=mix(clearFilm,film,smoothstep(.012,.086,edge)*(1.-smoothstep(.79,.91,rho)));
  }
  film=glaze(film,white,.94*puncture*beam(hole-.013,.026));
  // Clamp the final glints to the available alpha, including at rupture.
  pixel=vec4(clamp(film.rgb,vec3(0.),vec3(film.a)),film.a)*(border*visible);
}`;

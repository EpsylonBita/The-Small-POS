"""Render the Three.js character from its source directory with Blender 5.3 in background mode."""
import bpy, bmesh, json, sys
from pathlib import Path
from mathutils import Vector

scene = bpy.context.scene
bpy.ops.object.select_all(action='SELECT')
bpy.ops.object.delete(use_global=False)
args = sys.argv[sys.argv.index('--')+1:] if '--' in sys.argv else []
data = json.loads(Path('pip.json').read_text())
fast = 'study' in args
scene.render.engine = 'CYCLES'
scene.cycles.samples = 4 if fast else 5
scene.cycles.max_bounces = 4
scene.cycles.diffuse_bounces = 2
scene.cycles.glossy_bounces = 3
scene.cycles.use_denoising = True
scene.cycles.use_adaptive_sampling = True
scene.cycles.adaptive_threshold = .075
scene.render.resolution_x = 304
scene.render.resolution_y = 304
scene.render.resolution_percentage = 100
scene.render.film_transparent = True
scene.render.image_settings.file_format = 'PNG'
scene.render.image_settings.color_mode = 'RGBA'
scene.render.use_persistent_data = True
scene.render.fps = data['fps']
scene.frame_end = data['frames']
scene.view_settings.view_transform = 'Khronos PBR Neutral'
scene.view_settings.exposure = -.9
world = scene.world
if not world.node_tree: world.use_nodes = True
back = world.node_tree.nodes.get('Background')
back.inputs[0].default_value = (.36,.39,.46,1)
back.inputs[1].default_value = .63

def finish(name, base, metal, rough, coat=.0):
    m = bpy.data.materials.new(name)
    if not m.node_tree: m.use_nodes = True
    shader = m.node_tree.nodes.get('Principled BSDF')
    for k,v in [('Base Color',(*base,1)),('Metallic',metal),('Roughness',rough),
                ('Coat Weight',coat),('Coat Roughness',.145)]:
        shader.inputs[k].default_value = v
    return m

materials = {
    'lemon':finish('Marigold enamel',(1,.586,.009),.035,.40,.12),
    'gold':finish('Polished brass',(1,.50,.045),.82,.20,.30),
    'ink':finish('Cocoa',(.026,.013,.009),.04,.29,.07),
    'rose':finish('Blush',(1,.157,.04),0,.56),
    'orange':finish('Orange',(.99,.238,.012),0,.4),
    'pearl':finish('Pearl',(1,.99,.94),0,.18),
}

night = data.get('night', False)
if night:
    def glow(name, base, strength):
        mat = finish(name, base, .03, .34, .14)
        shader = mat.node_tree.nodes.get('Principled BSDF')
        shader.inputs['Emission Color'].default_value = (*base, 1)
        shader.inputs['Emission Strength'].default_value = strength
        return mat

    materials.update({
        'lemon':finish('Blueberry enamel',(.129,.125,.61),.03,.43,.13),
        'starlight':glow('Starlight',(1,.635,.095),2.1),
        'orange':glow('Apricot',(1,.39,.018),.28),
        'rose':glow('Peony',(1,.12,.135),.4),
        'ink':finish('Midnight',(.009,.006,.028),.035,.26,.15),
    })
    back.inputs[0].default_value = (.34,.39,.74,1)

def make_object(name, mesh):
    o=bpy.data.objects.new(name,mesh)
    scene.collection.objects.link(o)
    return o

def triples(flat):
    return list(zip(*[iter(flat)]*3))

for part in data['parts']:
    mesh = bpy.data.meshes.new(part['name'])
    mesh.from_pydata(triples(part['xyz']),[],triples(part['faces']))
    bm=bmesh.new()
    bm.from_mesh(mesh)
    bmesh.ops.remove_doubles(bm,verts=bm.verts[:],dist=.00002)
    bmesh.ops.recalc_face_normals(bm,faces=bm.faces[:])
    bm.to_mesh(mesh)
    bm.free()
    mesh.update()
    for poly in mesh.polygons: poly.use_smooth=True
    obj=make_object(part['name'],mesh)
    obj.data.materials.append(materials[part['mat']])
    obj.rotation_mode='QUATERNION'
    for i,(pos,quat,scale) in enumerate(part['motion'],1):
        obj.location=pos
        obj.rotation_quaternion=(quat[3],*quat[:3])
        obj.scale=scale
        for channel in ['location','rotation_quaternion','scale']:
            obj.keyframe_insert(data_path=channel,frame=i)

# Radial contact falloff on transparent film, independent of the application's theme.
def contact():
    bpy.ops.mesh.primitive_plane_add(size=2.98,location=(0,0,.495))
    o=bpy.context.object
    o.name='Penumbra'
    o.visible_shadow=False
    o.visible_glossy=False
    o.visible_diffuse=False
    m=bpy.data.materials.new('Contact on glass')
    if not m.node_tree: m.use_nodes=True
    nodes=m.node_tree.nodes
    link=m.node_tree.links.new
    nodes.clear()
    coords=nodes.new('ShaderNodeTexCoord')
    radial=nodes.new('ShaderNodeVectorMath')
    radial.operation='DISTANCE'
    radial.inputs[1].default_value=(.5,.5,0)
    link(coords.outputs['UV'],radial.inputs[0])
    ramp=nodes.new('ShaderNodeValToRGB')
    ramp.color_ramp.interpolation='EASE'
    ramp.color_ramp.elements[0].color=(.50,.50,.50,1)
    for d,amount in [(.27,.55),(.306,.63),(.343,.85),(.392,.96),(.47,1)]:
        ramp.color_ramp.elements.new(d).color=(amount,amount,amount,1)
    link(radial.outputs['Value'],ramp.inputs[0])
    trans=nodes.new('ShaderNodeBsdfTransparent')
    link(ramp.outputs['Color'],trans.inputs[0])
    link(trans.outputs[0],nodes.new('ShaderNodeOutputMaterial').inputs['Surface'])
    o.data.materials.append(m)
contact()

def aim(obj,at):
    obj.rotation_euler=(Vector(at)-obj.location).to_track_quat('-Z','Y').to_euler()
def box(name, pos, w, h, energy, tint):
    light=bpy.data.lights.new(name,'AREA')
    light.energy=energy
    light.shape='ELLIPSE' if name in ['Window','Crown'] else 'RECTANGLE'
    light.size=w
    light.size_y=h
    light.color=tint
    o=make_object(name,light)
    o.location=pos
    aim(o,(0,0,1))

if night:
    box('Window',(-3.7,-4.6,6),3.35,3.9,805,(.93,.95,1))
    box('Strip',(3.4,1.2,2.8),1.8,4.4,760,(.34,.61,1))
    box('Hair light',(-2.3,3.5,4.65),3.75,1.6,940,(.76,.60,1))
    box('Low bounce',(.2,-4.5,1.25),4,.9,68,(1,.88,.92))
else:
    box('Window',(-3.7,-4.6,6),3.35,3.9,780,(1,.96,.89))
    box('Strip',(4.9,-1.0,3.25),1.2,4.4,445,(.92,.95,1))
    box('Hair light',(-1.7,3.5,4.65),3.75,1.6,810,(1,.90,.72))
    box('Low bounce',(.2,-4.5,1.25),4,.9,32,(1,.96,.92))
box('Crown',(.1,0,6),4.8,1.4,58,(1,1,1))
camdata=bpy.data.cameras.new('Still')
camdata.type='ORTHO'
camdata.ortho_scale=3.2
cam=make_object('Still',camdata)
cam.location=(0,-9,3.0)
aim(cam,(0,0,1.65))
scene.camera=cam

def render(frame,directory):
    Path(directory).mkdir(exist_ok=True)
    scene.frame_set(frame)
    scene.render.filepath=str(Path(directory,f'{frame:03d}.png').resolve())
    bpy.ops.render.render(write_still=True)

if fast:
    for i in data['study']:
        render(i,'study')
else:
    scene.frame_set(1)
    bpy.ops.wm.save_as_mainfile(filepath=str(Path('Pip.blend').resolve()),compress=True)
    selection = [int(arg) for arg in args] if args else range(1, scene.frame_end+1)
    for frame in selection:
        render(frame,'frames')

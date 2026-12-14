// Lifecycle loop: create a small scene with a guarded (keyed) script.run, save
// it, reopen the saved file, render one small preview, and export the scene.
await tools.ba.session_reset({ width: 64, height: 64, samples: 1 })

// One guarded build: the same operation id + arguments replay instead of
// re-running if the reply is ever lost.
await tools.ba.script_run({
  code: `bpy.ops.mesh.primitive_cube_add({size: 2, location: [0, 0, 1]})
C.active_object.name = 'Hero'
const light = D.objects.new('Sun', D.lights.new('Sun', 'SUN'))
C.scene.collection.objects.link(light)
light.data.energy = 3
light.rotation_euler = [40 * Math.PI / 180, 0, 30 * Math.PI / 180]
const cam = D.objects.new('Cam', D.cameras.new('Cam'))
C.scene.collection.objects.link(cam)
cam.location = [0, -8, 3]
cam.rotation_euler = Vector([1.5, 0, 1]).sub(cam.location).to_track_quat('-Z', 'Y').to_euler()
C.scene.camera = cam
return true`,
  operation: { id: "lifecycle-build-1" },
})

const scene = await tools.ba.scene_inspect({})
const names = scene.objects.map((o) => o.name)

const outDir = "/tmp/ba-lifecycle-" + Date.now()
const saved = await tools.ba.session_save({ path: outDir + "/scene.blend" })
const reopened = await tools.ba.session_open({ path: outDir + "/scene.blend" })
const after = await tools.ba.scene_inspect({})
const render = await tools.ba.render_frame({
  preset: "eevee_fast",
  width: 64,
  height: 64,
  path: outDir + "/preview.png",
})
const exported = await tools.ba.asset_export({ path: outDir + "/scene.glb", objects: ["Hero"] })

return {
  names,
  saved_bytes: saved.bytes,
  reopened_objects: reopened.object_count,
  after_objects: after.objects.length,
  render: { width: render.width, height: render.height, path: render.path },
  export_path: exported.path ?? outDir + "/scene.glb",
}

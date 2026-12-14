# Pip, the empty orders character

The desktop app plays short sequences of Blender poses. Pip drops into the empty lane, pauses for 30 seconds between activities and jumps away as soon as an order arrives. The title fades independently and the cards remain interactive during the exit. No WebGL context or network connection is required.

To regenerate, copy these scripts into a scratch folder. Use Node 24 and Blender 5.3.

```sh
npm install --no-save three@0.180.0 sharp@0.35.4
node model.mjs
blender --background --factory-startup --python-exit-code 1 --python render.py -- study
blender --background --factory-startup --python-exit-code 1 --python render.py
node encode.cjs
```

Three.js builds the meshes and samples the joint poses. The study renders a selection of poses for review. The full render saves Pip.blend with the unique poses on its timeline and a PNG for each pose. The encoder saves a WebP atlas, its clip timings in [zero-based pose, milliseconds] pairs and a separate still for reduced motion. Copy pip.webp, pip-poses.webp and pip-motion.json together into src/renderer/assets. Walking distance in the player uses the stride and camera width from the rig.

For the night skin repeat the commands in another scratch folder using `node model.mjs --night`. This adds the gold crescent and stars to the head and selects the night materials and lights. Verify that `pip-night-motion.json` matches the daytime motion data. Copy only `pip-night.webp` and `pip-night-poses.webp` into the assets folder. Both skins use the same player and timeline so theme changes preserve the pose.

The peekaboo, clap, sneeze, balance and spin clips follow the original walk cycles. They share the neutral pose at index 0. Each atlas tile is resized separately to keep both dimensions within 4096 px, while the standalone still retains its full 304 px resolution.

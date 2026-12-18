'use client'

import { useSyncExternalStore } from 'react'
import { motion } from 'framer-motion'
import { useTheme } from '../contexts/theme-context'

const reducedMotion = typeof window !== 'undefined'
  ? window.matchMedia?.('(prefers-reduced-motion: reduce)')
  : undefined

function subscribeToMotion(change: () => void) {
  reducedMotion?.addEventListener('change', change)
  document.addEventListener('visibilitychange', change)
  return () => {
    reducedMotion?.removeEventListener('change', change)
    document.removeEventListener('visibilitychange', change)
  }
}

const canAnimate = () => !document.hidden && !reducedMotion?.matches

// One transform track per orb lets WebView2 run the drift on the compositor.
const origin = 'translate(0vw, 0vh) scale(1)'
const upperLeft = [origin, 'translate(70vw, 60vh) scale(1.4)', 'translate(20vw, 30vh) scale(0.9)', 'translate(50vw, 80vh) scale(1.2)', origin]
const lowerRight = [origin, 'translate(-60vw, -50vh) scale(0.8)', 'translate(-20vw, -70vh) scale(1.3)', 'translate(-40vw, -30vh) scale(0.95)', origin]
const upperRight = [origin, 'translate(-30vw, 70vh) scale(1.2)', 'translate(20vw, 40vh) scale(0.85)', 'translate(-10vw, 80vh) scale(1.1)', origin]
const rightCenter = [origin, 'translate(-50vw, 40vh) scale(1.3)', 'translate(10vw, -20vh) scale(0.9)', 'translate(-30vw, 60vh) scale(1.15)', origin]
const lowerLeft = [origin, 'translate(60vw, -60vh) scale(0.9)', 'translate(30vw, -30vh) scale(1.25)', 'translate(80vw, -50vh) scale(0.95)', origin]
const center = [origin, 'translate(40vw, -45vh) scale(1.15)', 'translate(-35vw, 55vh) scale(0.95)', 'translate(25vw, -25vh) scale(1.3)', origin]

export default function AnimatedBackground() {
  const { resolvedTheme } = useTheme()
  const animate = useSyncExternalStore(subscribeToMotion, canAnimate, () => false)
  const isDark = resolvedTheme === 'dark'

  // The 1.4.168 gradients rely on a rounded, blurred surface for their soft edges.
  const lightOrbGradient = 'radial-gradient(circle, #000000 0%, #3f3f46 35%, #facc15 55%, #fef08a 70%, transparent 100%)'
  const darkOrbGradient = 'radial-gradient(circle, #ffffff 0%, #fef08a 35%, #facc15 55%, #eab308 70%, transparent 100%)'
  // Static layers have no blur. Fade fully before reaching the sides of their boxes.
  const stillGradient = (isDark ? darkOrbGradient : lightOrbGradient).replace('circle,', 'circle closest-side,')

  return (
    <div aria-hidden="true" className={`fixed inset-0 overflow-hidden pointer-events-none ${isDark ? 'bg-black' : 'bg-white'}`}>
      {!animate ? (
        <div className="absolute inset-0 opacity-50" style={{
          backgroundImage: `${stillGradient}, ${stillGradient}`,
          backgroundRepeat: 'no-repeat',
          backgroundSize: '760px 760px, 680px 680px',
          backgroundPosition: 'left -160px top -180px, right -100px bottom -150px',
        }} />
      ) : (
        <>
          {/* Lava lamp blobs retain the warm yellow edges and contrasting cores. */}
          {!isDark && (
            <>
              <motion.div className="absolute w-[700px] h-[700px] rounded-full blur-[100px] opacity-70"
                style={{ background: lightOrbGradient, left: '-10%', top: '-10%' }} animate={{ transform: upperLeft }}
                transition={{ duration: 25, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[600px] h-[600px] rounded-full blur-[90px] opacity-65"
                style={{ background: lightOrbGradient, right: '-10%', bottom: '-10%' }} animate={{ transform: lowerRight }}
                transition={{ duration: 22, delay: 2, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[550px] h-[550px] rounded-full blur-[85px] opacity-60"
                style={{ background: lightOrbGradient, left: '50%', top: '-10%' }} animate={{ transform: upperRight }}
                transition={{ duration: 28, delay: 4, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[650px] h-[650px] rounded-full blur-[95px] opacity-55"
                style={{ background: lightOrbGradient, left: '70%', bottom: '30%' }} animate={{ transform: rightCenter }}
                transition={{ duration: 24, delay: 1, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[500px] h-[500px] rounded-full blur-[80px] opacity-65"
                style={{ background: lightOrbGradient, left: '10%', bottom: '-10%' }} animate={{ transform: lowerLeft }}
                transition={{ duration: 26, delay: 3, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[580px] h-[580px] rounded-full blur-[88px] opacity-60"
                style={{ background: lightOrbGradient, right: '30%', top: '40%' }} animate={{ transform: center }}
                transition={{ duration: 27, delay: 5, repeat: Infinity, ease: 'easeInOut' }} />
            </>
          )}
          {isDark && (
            <>
              <motion.div className="absolute w-[700px] h-[700px] rounded-full blur-[100px] opacity-50"
                style={{ background: darkOrbGradient, left: '-10%', top: '-10%' }} animate={{ transform: upperLeft }}
                transition={{ duration: 25, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[600px] h-[600px] rounded-full blur-[90px] opacity-45"
                style={{ background: darkOrbGradient, right: '-10%', bottom: '-10%' }} animate={{ transform: lowerRight }}
                transition={{ duration: 22, delay: 2, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[550px] h-[550px] rounded-full blur-[85px] opacity-40"
                style={{ background: darkOrbGradient, left: '50%', top: '-10%' }} animate={{ transform: upperRight }}
                transition={{ duration: 28, delay: 4, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[650px] h-[650px] rounded-full blur-[95px] opacity-35"
                style={{ background: darkOrbGradient, left: '70%', bottom: '30%' }} animate={{ transform: rightCenter }}
                transition={{ duration: 24, delay: 1, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[500px] h-[500px] rounded-full blur-[80px] opacity-45"
                style={{ background: darkOrbGradient, left: '10%', bottom: '-10%' }} animate={{ transform: lowerLeft }}
                transition={{ duration: 26, delay: 3, repeat: Infinity, ease: 'easeInOut' }} />
              <motion.div className="absolute w-[580px] h-[580px] rounded-full blur-[88px] opacity-40"
                style={{ background: darkOrbGradient, right: '30%', top: '40%' }} animate={{ transform: center }}
                transition={{ duration: 27, delay: 5, repeat: Infinity, ease: 'easeInOut' }} />
            </>
          )}
        </>
      )}
      {/* Theme-based gradient overlay */}
      <div className={`absolute inset-0 bg-linear-to-br ${isDark ? 'from-black/30 via-black/10 to-black/20' : 'from-white/30 via-white/10 to-white/20'}`} />

      {/* Glass blur effect */}
      <div className="absolute inset-0 backdrop-blur-[1px]" />

      {/* Grain/Noise Effect */}
      <div
        className={`absolute inset-0 pointer-events-none mix-blend-overlay ${isDark ? 'opacity-[0.12]' : 'opacity-[0.15]'}`}
        style={{
          backgroundImage: `url("data:image/svg+xml,%3Csvg viewBox='0 0 400 400' xmlns='http://www.w3.org/2000/svg'%3E%3Cfilter id='noiseFilter'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='0.9' numOctaves='4' stitchTiles='stitch'/%3E%3C/filter%3E%3Crect width='100%25' height='100%25' filter='url(%23noiseFilter)'/%3E%3C/svg%3E")`,
          backgroundRepeat: 'repeat',
        }}
      />
    </div>
  )
}

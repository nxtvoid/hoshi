import tailwindcss from '@tailwindcss/vite'
import { defineConfig } from 'astro/config'

const domain = process.env.VERCEL_PROJECT_PRODUCTION_URL

export default defineConfig({
  site: domain && `https://${domain}`,
  vite: {
    plugins: [tailwindcss()],
    server: { fs: { allow: ['../..'] } }
  }
})

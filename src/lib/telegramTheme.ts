const WALLPAPER_SVG = `<svg xmlns="http://www.w3.org/2000/svg" width="220" height="220" viewBox="0 0 220 220">
<g fill="none" stroke="#77778c" stroke-width="1.4" opacity="0.28">
<path d="M20 30h36a6 6 0 0 1 6 6v16a6 6 0 0 1-6 6H38l-8 8v-8H20a6 6 0 0 1-6-6V36a6 6 0 0 1 6-6z"/>
<circle cx="170" cy="40" r="12"/>
<path d="M150 95l16 10-16 10 4-10z"/>
<path d="M35 120c10-14 26-14 36 0M45 145l8 8 8-8"/>
<rect x="150" y="140" width="36" height="26" rx="6"/>
<path d="M95 60l5 10 11 1-8 8 2 11-10-5-10 5 2-11-8-8 11-1z"/>
<path d="M80 170c8-10 20-10 28 0M88 185l6 6 6-6"/>
<circle cx="105" cy="25" r="5"/>
<path d="M195 185h-30M10 195l12-12M190 95l10-10"/>
</g>
<g fill="#8b5cf6" opacity="0.12">
<circle cx="60" cy="80" r="4"/><circle cx="190" cy="120" r="3"/><circle cx="120" cy="195" r="4"/><circle cx="20" cy="160" r="3"/>
</g>
</svg>`;

export const TELEGRAM_WALLPAPER_URL = `url("data:image/svg+xml,${encodeURIComponent(WALLPAPER_SVG)}")`;

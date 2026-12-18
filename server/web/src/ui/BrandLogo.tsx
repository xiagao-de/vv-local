// VV近程 (vv-local) horizontal brand lockup: indigo VV tile beside geometric vv-local wordmark.

const LEFT_V =
  'M 6.77 17.11 L 22.39 79.05 Q 23.00 82.00 26.20 82.00 L 34.30 82.00 Q 37.50 82.00 38.45 78.95 L 58.05 17.05 Q 59.00 14.00 55.80 14.00 L 46.70 14.00 Q 43.50 14.00 42.58 17.07 L 31.42 54.43 Q 30.50 57.50 29.88 54.36 L 22.62 17.14 Q 22.00 14.00 18.80 14.00 L 9.20 14.00 Q 6.00 14.00 6.77 17.11 Z';

const RIGHT_V =
  'M 69.77 17.11 L 85.39 79.05 Q 86.00 82.00 89.20 82.00 L 97.30 82.00 Q 100.50 82.00 101.45 78.95 L 121.05 17.05 Q 122.00 14.00 118.80 14.00 L 109.70 14.00 Q 106.50 14.00 105.58 17.07 L 94.42 54.43 Q 93.50 57.50 92.88 54.36 L 85.62 17.14 Q 85.00 14.00 81.80 14.00 L 72.20 14.00 Q 69.00 14.00 69.77 17.11 Z';

export function BrandLogo({ height = 22 }: { height?: number }) {
  return (
    <svg
      className="brand-logo"
      height={height}
      width={(height * 760) / 160}
      viewBox="20 18 760 160"
      role="img"
      aria-label="vv-local"
    >
      <defs>
        <linearGradient id="vvWebTileGrad" x1="0%" y1="0%" x2="100%" y2="100%">
          <stop offset="0%" stopColor="#818CF8" />
          <stop offset="55%" stopColor="#4F46E5" />
          <stop offset="100%" stopColor="#3730A3" />
        </linearGradient>
      </defs>
      <rect x="24" y="22" width="152" height="152" rx="34" fill="url(#vvWebTileGrad)" />
      <g transform="translate(44 54) scale(0.875)">
        <path fill="#FFFFFF" d={LEFT_V} />
        <path fill="#E0F2FE" d={RIGHT_V} />
      </g>
      <g transform="translate(218 36) scale(1.06)" fill="none" stroke="currentColor" strokeWidth={14} strokeLinecap="round" strokeLinejoin="round">
        <path d="M 10 38 L 34 106 L 58 38" />
        <path d="M 78 38 L 102 106 L 126 38" />
        <line x1="150" y1="74" x2="180" y2="74" />
        <line x1="206" y1="14" x2="206" y2="108" />
        <circle cx="266" cy="73" r="34" />
        <path d="M 381.5 50.5 A 34 34 0 1 0 381.5 95.5" />
        <circle cx="438" cy="73" r="34" />
        <line x1="472" y1="39" x2="472" y2="108" />
        <line x1="496" y1="14" x2="496" y2="108" />
      </g>
    </svg>
  );
}

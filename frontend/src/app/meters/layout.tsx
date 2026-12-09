import type { Metadata, Viewport } from "next";

export const metadata: Metadata = {
  title: "Audio monitor",
  appleWebApp: { capable: true, title: "Audio monitor", statusBarStyle: "black-translucent" },
};

// Fixed scale: a meter page should not zoom when tapped twice.
export const viewport: Viewport = {
  width: "device-width",
  initialScale: 1,
  maximumScale: 1,
  userScalable: false,
  viewportFit: "cover",
  themeColor: "#0b0c0e",
};

export default function MetersLayout({ children }: { children: React.ReactNode }) {
  return children;
}

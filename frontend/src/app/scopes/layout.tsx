import type { Metadata, Viewport } from "next";

export const metadata: Metadata = {
  title: "Scopes",
  appleWebApp: { capable: true, title: "Scopes", statusBarStyle: "black-translucent" },
};

export const viewport: Viewport = {
  width: "device-width",
  initialScale: 1,
  maximumScale: 1,
  userScalable: false,
  viewportFit: "cover",
  themeColor: "#050607",
};

export default function ScopesLayout({ children }: { children: React.ReactNode }) {
  return children;
}

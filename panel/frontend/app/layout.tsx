import { Geist, Geist_Mono } from "next/font/google";
import { Suspense } from "react";

import "./globals.css";
import { ThemeProvider } from "@/components/theme-provider";
import { Toaster } from "@/components/ui/sonner";
import { TooltipProvider } from "@/components/ui/tooltip";
import { RefineContext } from "./_refine_context";
import { cn } from "@/lib/utils";

const geist = Geist({ subsets: ["latin"], variable: "--font-sans" });
const fontMono = Geist_Mono({ subsets: ["latin"], variable: "--font-mono" });
const paletteBootScript = `(function(){try{var p=localStorage.getItem("gitee-panel-palette");if(p){document.documentElement.dataset.palette=p}else{document.documentElement.dataset.palette="slate"}}catch(e){}})();`;

export const metadata = {
  title: "Gitee Key 扫描控制台",
  description: "Gitee 公开仓库 AI Key 泄漏扫描、验证与覆盖控制台",
};

export default function RootLayout({
  children,
}: Readonly<{ children: React.ReactNode }>) {
  return (
    <html
      lang="zh-CN"
      data-palette="slate"
      suppressHydrationWarning
      className={cn("antialiased", fontMono.variable, "font-sans", geist.variable)}
    >
      <head>
        <script dangerouslySetInnerHTML={{ __html: paletteBootScript }} />
      </head>
      <body>
        <ThemeProvider>
          <TooltipProvider>
            <Suspense fallback={null}>
              <RefineContext>{children}</RefineContext>
            </Suspense>
            <Toaster richColors />
          </TooltipProvider>
        </ThemeProvider>
      </body>
    </html>
  );
}

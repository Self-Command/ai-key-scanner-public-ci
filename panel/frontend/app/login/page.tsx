"use client";

import {
  KeyRound,
  Loader2,
  Radar,
  ScanSearch,
  ShieldCheck,
} from "lucide-react";
import { useRouter } from "next/navigation";
import { useEffect, useState } from "react";

import { ThemeMenu } from "@/components/layout/theme-menu";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { api } from "@/lib/api";

const features = [
  { icon: ScanSearch, title: "流水线扫描", text: "关键词发现、HEAD 与完整历史独立执行" },
  { icon: ShieldCheck, title: "多厂商验证", text: "额度优先，无额度接口时使用最小只读请求" },
  { icon: Radar, title: "覆盖与审计", text: "来源健康、假 Key 标签、原值访问全程留痕" },
];

export default function LoginPage() {
  const router = useRouter();
  const [username, setUsername] = useState("admin");
  const [password, setPassword] = useState("");
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);

  useEffect(() => {
    api.me().then(() => router.replace("/")).catch(() => undefined);
  }, [router]);

  async function submit(event: React.FormEvent) {
    event.preventDefault();
    setLoading(true);
    setError("");
    try {
      await api.login(username, password);
      router.replace("/");
    } catch (exc) {
      setError(exc instanceof Error ? exc.message : "登录失败");
    } finally {
      setLoading(false);
    }
  }

  return (
    <div className="relative flex min-h-svh items-center justify-center overflow-hidden p-4 sm:p-8">
      <div className="absolute right-4 top-4 z-10">
        <ThemeMenu />
      </div>
      <div className="brand-surface grid w-full max-w-5xl overflow-hidden rounded-3xl border shadow-2xl lg:grid-cols-[1.1fr_0.9fr]">
        <section className="hidden flex-col justify-between p-10 lg:flex">
          <div>
            <div className="flex size-12 items-center justify-center rounded-2xl bg-primary text-primary-foreground shadow-lg">
              <KeyRound className="size-6" />
            </div>
            <h1 className="mt-8 max-w-md text-4xl font-semibold tracking-tight">
              Gitee AI Key
              <br />
              暴露面控制台
            </h1>
            <p className="mt-4 max-w-md text-sm leading-6 text-muted-foreground">
              面向单一安全管理员的生产级扫描、验证、处置与审计工作台。
            </p>
          </div>
          <div className="mt-10 grid gap-3">
            {features.map((feature) => {
              const Icon = feature.icon;
              return (
                <div
                  key={feature.title}
                  className="flex items-start gap-3 rounded-xl border bg-background/55 p-3 backdrop-blur"
                >
                  <div className="flex size-8 shrink-0 items-center justify-center rounded-lg bg-primary/10 text-primary">
                    <Icon className="size-4" />
                  </div>
                  <div>
                    <div className="text-sm font-medium">{feature.title}</div>
                    <div className="mt-0.5 text-xs text-muted-foreground">
                      {feature.text}
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
        </section>

        <Card className="rounded-none border-0 bg-card/95 shadow-none backdrop-blur">
          <CardHeader className="space-y-3 p-8 pb-4">
            <div className="flex size-11 items-center justify-center rounded-xl bg-primary text-primary-foreground lg:hidden">
              <KeyRound className="size-5" />
            </div>
            <div>
              <CardTitle className="text-2xl">管理员登录</CardTitle>
              <CardDescription className="mt-1">
                输入账户凭据以进入安全控制台
              </CardDescription>
            </div>
          </CardHeader>
          <CardContent className="p-8 pt-4">
            <form className="space-y-5" onSubmit={submit}>
              <div className="space-y-2">
                <Label htmlFor="username">用户名</Label>
                <Input
                  id="username"
                  autoComplete="username"
                  value={username}
                  onChange={(event) => setUsername(event.target.value)}
                  required
                />
              </div>
              <div className="space-y-2">
                <Label htmlFor="password">密码</Label>
                <Input
                  id="password"
                  type="password"
                  autoComplete="current-password"
                  value={password}
                  onChange={(event) => setPassword(event.target.value)}
                  required
                  autoFocus
                />
              </div>
              {error ? (
                <div className="rounded-lg border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-destructive">
                  {error}
                </div>
              ) : null}
              <Button className="w-full" type="submit" disabled={loading} size="lg">
                {loading ? <Loader2 className="size-4 animate-spin" /> : null}
                {loading ? "正在验证…" : "进入控制台"}
              </Button>
            </form>
            <p className="mt-6 text-center text-[11px] leading-5 text-muted-foreground">
              凭据仅用于本地/私有部署管理员登录。
              <br />
              公网部署必须启用 HTTPS 和强密码。
            </p>
          </CardContent>
        </Card>
      </div>
    </div>
  );
}

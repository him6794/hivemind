import type { Metadata } from "next";
import { Suspense } from "react";
import { AuthorizeLocalAppPage } from "@/components/pages/authorize-local-app-page";

export const metadata: Metadata = {
  title: "授權 Master 登入 · Hivemind",
  robots: { index: false, follow: false },
};

// useSearchParams needs a Suspense boundary in a statically exported page.
export default function Page() {
  return (
    <Suspense fallback={null}>
      <AuthorizeLocalAppPage app="master" />
    </Suspense>
  );
}

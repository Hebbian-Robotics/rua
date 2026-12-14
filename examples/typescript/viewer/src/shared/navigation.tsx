import {
  CircleIcon,
  LayoutGridIcon,
  type LucideIcon,
  SettingsIcon,
  SquareIcon,
} from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { Alert } from "@/components/ui/alert.js";
import { Badge } from "@/components/ui/badge.js";
import { Button } from "@/components/ui/button.js";
import {
  Sidebar,
  SidebarContent,
  SidebarFooter,
  SidebarGroup,
  SidebarHeader,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  SidebarProvider,
  SidebarTrigger,
  useSidebar,
} from "@/components/ui/sidebar.js";
import { Tooltip } from "@/components/ui/tooltip.js";
import { errorMessage } from "../errors.js";
import { armControl } from "../manual-jobs.js";
import { useServerState } from "../use-server-state.js";
import "./navigation.css";

export type ViewerNavigationLink = {
  page: string;
  label: string;
  href: string;
  Icon: LucideIcon;
};

export const workspaceNavigationLinks = [
  {
    page: "workspace",
    label: "Workspace",
    href: "./#workspace",
    Icon: LayoutGridIcon,
  },
  {
    page: "settings",
    label: "Settings",
    href: "./#settings",
    Icon: SettingsIcon,
  },
] as const satisfies readonly ViewerNavigationLink[];

function ViewerFooter() {
  return (
    <footer className="viewer-footer">
      <a
        href="https://github.com/Hebbian-Robotics/rua"
        className="viewer-github-link"
      >
        <svg
          aria-hidden="true"
          viewBox="0 0 32 32"
          width="20"
          height="20"
          fill="currentColor"
        >
          <path
            fillRule="evenodd"
            clipRule="evenodd"
            d="M16 0C7.16 0 0 7.16 0 16C0 23.08 4.58 29.06 10.94 31.18C11.74 31.32 12.04 30.84 12.04 30.42C12.04 30.04 12.02 28.78 12.02 27.44C8 28.18 6.96 26.46 6.64 25.56C6.46 25.1 5.68 23.68 5 23.3C4.44 23 3.64 22.26 4.98 22.24C6.24 22.22 7.14 23.4 7.44 23.88C8.88 26.3 11.18 25.62 12.1 25.2C12.24 24.16 12.66 23.46 13.12 23.06C9.56 22.66 5.84 21.28 5.84 15.16C5.84 13.42 6.46 11.98 7.48 10.86C7.32 10.46 6.76 8.82 7.64 6.62C7.64 6.62 8.98 6.2 12.04 8.26C13.32 7.9 14.68 7.72 16.04 7.72C17.4 7.72 18.76 7.9 20.04 8.26C23.1 6.18 24.44 6.62 24.44 6.62C25.32 8.82 24.76 10.46 24.6 10.86C25.62 11.98 26.24 13.4 26.24 15.16C26.24 21.3 22.5 22.66 18.94 23.06C19.52 23.56 20.02 24.52 20.02 26.02C20.02 28.16 20 29.88 20 30.42C20 30.84 20.3 31.34 21.1 31.18C27.42 29.06 32 23.06 32 16C32 7.16 24.84 0 16 0V0Z"
          />
        </svg>
        <span className="sr-only">GitHub repository</span>
      </a>
    </footer>
  );
}

type ViewerShellProps = {
  current: string;
  onStop?: () => void;
  navigationLinks?: readonly ViewerNavigationLink[];
  statusIndicator?: ReactNode;
  armControls?: ReactNode;
  children: ReactNode;
};

export function ViewerShell({
  current,
  onStop,
  navigationLinks = workspaceNavigationLinks,
  statusIndicator,
  armControls,
  children,
}: ViewerShellProps) {
  return (
    <SidebarProvider className="viewer-layout">
      <ViewerNavigation
        current={current}
        onStop={onStop}
        navigationLinks={navigationLinks}
        statusIndicator={statusIndicator}
        armControls={armControls}
      />
      <div className="viewer-content flex min-w-0 flex-1 flex-col">
        <div className="flex-1">{children}</div>
        <ViewerFooter />
      </div>
    </SidebarProvider>
  );
}

function ViewerNavigation({
  current,
  onStop,
  navigationLinks,
  statusIndicator,
  armControls,
}: Pick<
  ViewerShellProps,
  "current" | "onStop" | "statusIndicator" | "armControls"
> & {
  navigationLinks: readonly ViewerNavigationLink[];
}) {
  const { isMobile, openMobile, setOpen, setOpenMobile } = useSidebar();
  const hasArmControls = Boolean(armControls);
  useEffect(() => {
    if (!isMobile) setOpenMobile(false);
  }, [isMobile, setOpenMobile]);

  const [revealRequest, setRevealRequest] = useState(0);
  const enableButtonContainer = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!hasArmControls) return;
    function revealArmControls(event: MouseEvent) {
      if (!(event.target instanceof Element)) return;
      if (
        !event.target.closest('a[href="#enable-arm"], [data-reveal-enable-arm]')
      ) {
        return;
      }
      event.preventDefault();
      if (isMobile) setOpenMobile(true);
      else setOpen(true);
      setRevealRequest((request) => request + 1);
    }
    document.addEventListener("click", revealArmControls);
    return () => document.removeEventListener("click", revealArmControls);
  }, [hasArmControls, isMobile, setOpen, setOpenMobile]);

  useEffect(() => {
    if (!revealRequest) return;
    const enableButton =
      enableButtonContainer.current?.querySelector<HTMLButtonElement>(
        "#enable-arm",
      );
    if (!enableButton) return;
    enableButton.setAttribute("data-highlighted", "");
    const frame = requestAnimationFrame(() => {
      enableButton.scrollIntoView({ block: "nearest" });
      enableButton.focus({ preventScroll: true });
    });
    const timeout = window.setTimeout(() => {
      enableButton.removeAttribute("data-highlighted");
    }, 4000);
    return () => {
      cancelAnimationFrame(frame);
      window.clearTimeout(timeout);
      enableButton.removeAttribute("data-highlighted");
    };
  }, [revealRequest]);

  const { serverState, connected } = useServerState();
  const [stopMessage, setStopMessage] = useState("");
  const [stopPending, setStopPending] = useState(false);
  const [stopFailed, setStopFailed] = useState(false);
  useEffect(() => {
    if (!stopMessage || stopPending || stopFailed) return;
    const timeout = window.setTimeout(() => setStopMessage(""), 5000);
    return () => window.clearTimeout(timeout);
  }, [stopMessage, stopPending, stopFailed]);
  async function stopArms(): Promise<void> {
    if (!connected || !serverState || stopPending) return;
    setStopPending(true);
    setStopFailed(false);
    onStop?.();
    setStopMessage("Stopping arms…");
    const results = await Promise.allSettled(
      serverState.arms.map((arm) => armControl(arm.arm).stop()),
    );
    const failures = results.flatMap((result, index) =>
      result.status === "rejected"
        ? [
            `${serverState.arms[index]?.arm ?? "Arm"}: ${errorMessage(result.reason)}`,
          ]
        : result.value.status === "refused"
          ? [`${serverState.arms[index]?.arm ?? "Arm"}: ${result.value.detail}`]
          : [],
    );
    setStopFailed(failures.length > 0);
    setStopPending(false);
    setStopMessage(failures.length ? failures.join(" · ") : "Stop requested.");
  }
  const stopDisabled = stopPending || !connected || !serverState?.arms.length;
  const stopControl = (
    <Tooltip
      text="Stop all connected arms"
      disabled={stopDisabled}
      className="flex"
    >
      <Button
        variant="stop"
        aria-label="Stop arms"
        className="w-full pointer-coarse:min-h-11 group-data-[collapsible=icon]/sidebar:size-8 group-data-[collapsible=icon]/sidebar:p-0"
        disabled={stopDisabled}
        onClick={() => void stopArms()}
      >
        <SquareIcon aria-hidden="true" className="fill-current" />
        <span className="group-data-[collapsible=icon]/sidebar:sr-only">
          Stop arms
        </span>
      </Button>
    </Tooltip>
  );
  const stopFeedback = (
    <StopFeedback message={stopMessage} failed={stopFailed} />
  );
  const connectionStatus = (
    <div
      role="status"
      title={
        connected
          ? "RUA server connected"
          : "RUA server offline. Check your network and the viewer terminal."
      }
    >
      <Badge variant={connected ? "outline" : "destructive"}>
        <CircleIcon
          aria-hidden="true"
          className={connected ? "fill-positive text-positive" : "fill-current"}
        />
        <span className="group-data-[collapsible=icon]/sidebar:sr-only">
          {connected ? "Server connected" : "Server offline"}
        </span>
      </Badge>
    </div>
  );

  return (
    <>
      <Sidebar collapsible="icon">
        <SidebarHeader className="flex-row items-center justify-between group-data-[collapsible=icon]/sidebar:flex-col">
          <SidebarMenuButton
            className="text-sidebar-foreground no-underline"
            render={
              <a href="./#workspace" aria-label="Hebbian RUA workspace" />
            }
            onClick={() => setOpenMobile(false)}
          >
            <img
              className="shrink-0"
              src="./hebbian-logo.svg"
              alt=""
              width="16"
              height="16"
            />
            <span className="group-data-[collapsible=icon]/sidebar:sr-only">
              Hebbian <strong>RUA</strong>
            </span>
          </SidebarMenuButton>
          {!isMobile && <SidebarTrigger />}
        </SidebarHeader>
        <SidebarContent>
          <SidebarGroup>
            <nav aria-label="Main navigation">
              <SidebarMenu className="m-0 list-none p-0">
                {navigationLinks.map(({ page, label, href, Icon }) => (
                  <SidebarMenuItem key={href}>
                    <SidebarMenuButton
                      isActive={current === page}
                      className="text-sidebar-foreground no-underline data-active:bg-sidebar-selected data-active:text-sidebar-selected-foreground pointer-coarse:min-h-11"
                      render={
                        <a
                          href={href}
                          aria-current={current === page ? "page" : undefined}
                          title={label}
                          onClick={() => setOpenMobile(false)}
                        />
                      }
                    >
                      <Icon aria-hidden="true" />
                      <span className="group-data-[collapsible=icon]/sidebar:sr-only">
                        {label}
                      </span>
                    </SidebarMenuButton>
                  </SidebarMenuItem>
                ))}
              </SidebarMenu>
            </nav>
          </SidebarGroup>
          <SidebarGroup className="gap-2 group-data-[collapsible=icon]/sidebar:hidden">
            {statusIndicator}
            {armControls && (
              <div className="viewer-arm-controls" ref={enableButtonContainer}>
                {armControls}
              </div>
            )}
          </SidebarGroup>
        </SidebarContent>
        <SidebarFooter className="border-t border-sidebar-border">
          {connectionStatus}
          {stopControl}
          <div className="group-data-[collapsible=icon]/sidebar:absolute group-data-[collapsible=icon]/sidebar:bottom-2 group-data-[collapsible=icon]/sidebar:left-full group-data-[collapsible=icon]/sidebar:w-max">
            {stopFeedback}
          </div>
        </SidebarFooter>
      </Sidebar>
      <header className="shrink-0 border-b border-sidebar-border bg-sidebar px-2 py-1 md:hidden">
        <div className="flex flex-wrap items-center gap-2">
          <SidebarTrigger className="pointer-coarse:size-11" />
          {connectionStatus}
          <div className="ms-auto">{stopControl}</div>
        </div>
        {!openMobile && stopFeedback}
      </header>
    </>
  );
}

function StopFeedback({
  message,
  failed,
}: {
  message: string;
  failed: boolean;
}) {
  return (
    <div className="empty:absolute" role="status">
      {message && (
        <Alert
          role="presentation"
          variant={failed ? "destructive" : "default"}
          className="max-h-32 max-w-88 overflow-y-auto wrap-anywhere"
        >
          {message}
        </Alert>
      )}
    </div>
  );
}

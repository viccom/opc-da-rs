import type { ReactNode } from "react";
import { Icon, type IconName } from "./Icon";

interface CardProps {
    icon: IconName;
    title: string;
    actions?: ReactNode;
    children: ReactNode;
    bodyClassName?: string;
}

/** Equal-height top card with a fixed header and its own scrollable body. */
export function Card({ icon, title, actions, children, bodyClassName }: CardProps) {
    return (
        <section className="card">
            <header className="card-header">
                <Icon name={icon} size={16} className="card-header-icon" />
                <span className="card-title">{title}</span>
                {actions && <div className="card-actions">{actions}</div>}
            </header>
            <div className={`card-body${bodyClassName ? ` ${bodyClassName}` : ""}`}>
                {children}
            </div>
        </section>
    );
}

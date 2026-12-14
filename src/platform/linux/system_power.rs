//! Remote shutdown and restart through systemd-logind, the session manager
//! every mainstream distribution runs. The request is non-interactive: when
//! polkit wants an administrator's approval for the signed-in user, the host
//! reports that instead of prompting on its own screen.
use anyhow::{Context, Result, bail};
use zbus::blocking::{Connection, Proxy};

fn manager(connection: &Connection) -> Result<Proxy<'static>> {
    Proxy::new(
        connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .context("systemd-logind 不可用")
}

fn allowed(manager: &Proxy<'_>, method: &str, what: &str) -> Result<()> {
    let answer: String = manager
        .call(method, &())
        .with_context(|| format!("查詢{what}權限失敗"))?;
    match answer.as_str() {
        "yes" => Ok(()),
        "challenge" => bail!("{what}需要管理員授權，請在本機 polkit 中允許目前使用者"),
        _ => bail!("系統策略不允許目前使用者{what}"),
    }
}

pub(crate) fn probe() -> Result<()> {
    let connection = Connection::system().context("連線系統總線失敗")?;
    let manager = manager(&connection)?;
    allowed(&manager, "CanPowerOff", "關機")?;
    allowed(&manager, "CanReboot", "重新啟動")
}

pub(crate) fn execute(action: crate::features::host::power::Action) -> Result<()> {
    let connection = Connection::system().context("連線系統總線失敗")?;
    let manager = manager(&connection)?;
    let (check, method, what) = match action {
        crate::features::host::power::Action::Shutdown => ("CanPowerOff", "PowerOff", "關機"),
        crate::features::host::power::Action::Reboot => ("CanReboot", "Reboot", "重新啟動"),
    };
    allowed(&manager, check, what)?;
    manager
        .call::<_, _, ()>(method, &(false,))
        .with_context(|| format!("systemd-logind 未接受{what}請求"))
}

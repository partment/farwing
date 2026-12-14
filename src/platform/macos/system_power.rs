pub(crate) fn probe() -> anyhow::Result<()> {
    anyhow::bail!("不允許遠端關閉或重新啟動 Mac")
}
pub(crate) fn execute(_: crate::features::host::power::Action) -> anyhow::Result<()> {
    probe()
}

use std::convert::TryFrom;
use std::fs;
use ya_agreement_utils::AgreementView;

#[test]
fn test_parsing() -> anyhow::Result<()> {
    let dir = tempfile::Builder::new().prefix("test1").tempdir()?;
    let agrement_json = include_str!("agreement-9ce65424.json");
    let file = dir.path().join("agreement-9ce65424.json");
    fs::write(&file, agrement_json)?;
    eprintln!("file = {}", file.display());

    let _view = AgreementView::try_from(&file)?;
    Ok(())
}

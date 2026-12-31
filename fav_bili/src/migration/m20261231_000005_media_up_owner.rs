use sea_orm_migration::{prelude::*, schema::*, sea_orm::Statement};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(MediaUp::Table)
                    .add_column(boolean(MediaUp::IsOwner).default(false))
                    .to_owned(),
            )
            .await?;

        let backend = manager.get_database_backend();
        let db = manager.get_connection();
        // One-time backfill: medias linked to a single UP record that UP as authoritative owner.
        db.execute(Statement::from_string(
            backend,
            r#"UPDATE media_up SET is_owner = 1 WHERE id IN (SELECT id FROM media_up GROUP BY id HAVING COUNT(*) = 1);"#,
        ))
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(MediaUp::Table)
                    .drop_column(MediaUp::IsOwner)
                    .to_owned(),
            )
            .await?;

        Ok(())
    }
}

#[derive(DeriveIden)]
enum MediaUp {
    Table,
    IsOwner,
}

use sea_orm_migration::{prelude::*, schema::*, sea_orm::Statement};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager.has_column("media_up", "is_owner").await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(MediaUp::Table)
                        .add_column(boolean(MediaUp::IsOwner).default(false))
                        .to_owned(),
                )
                .await?;
        }

        let backend = manager.get_database_backend();
        let db = manager.get_connection();
        // One-time idempotent backfill: medias linked to a single UP record that UP as
        // authoritative owner (safe to resume/re-run if interrupted on SQLite).
        db.execute(Statement::from_string(
            backend,
            r#"UPDATE media_up SET is_owner = 1 WHERE is_owner = 0 AND id IN (SELECT id FROM media_up GROUP BY id HAVING COUNT(*) = 1);"#,
        ))
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_column("media_up", "is_owner").await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(MediaUp::Table)
                        .drop_column(MediaUp::IsOwner)
                        .to_owned(),
                )
                .await?;
        }

        Ok(())
    }
}

#[derive(DeriveIden)]
enum MediaUp {
    Table,
    IsOwner,
}
